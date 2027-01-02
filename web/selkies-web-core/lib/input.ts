/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */
/*
 * Licensed to the Apache Software Foundation (ASF) under one
 * or more contributor license agreements.  See the NOTICE file
 * distributed with this work for additional information
 * regarding copyright ownership.  The ASF licenses this file
 * to you under the Apache License, Version 2.0 (the
 * "License"); you may not use this file except in compliance
 * with the License.  You may obtain a copy of the License at
 *
 *   http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing,
 * software distributed under the License is distributed on an
 * "AS IS" BASIS, WITHOUT WARRANTIES OR CONDITIONS OF ANY
 * KIND, either express or implied.  See the License for the
 * specific language governing permissions and limitations
 * under the License.
 */

/**
 * Keyboard, pointer, touch, wheel, and gamepad capture on the stream element,
 * sent to the server as the text messages of the input protocol.
 *
 * Keyboard: every event resolves to an X11 keysym through noVNC's key tables
 * and `KeyboardUtil`, and what is held server-side is tracked per physical
 * code so a keyup releases what its keydown pressed. While anything is held a
 * `kh` heartbeat repeats the held keysyms so the server can release keys whose
 * keyup was lost, and modifiers a trusted event reports up are healed. A
 * shortcut's key whose keyup the OS swallowed is let go once its modifiers
 * are up and the autorepeat a held key would give is overdue; an Alt chord's
 * key goes at once while the session has shown no autorepeat of its kind. IME
 * composition streams the preedit as momentary presses diffed per codepoint,
 * or, under `ime_preedit` `page`, shows it in a box on the page and sends
 * only the commit; a shortcut chord pressed mid-composition is held until the
 * commit lands so it applies after the text. A soft keyboard types into the
 * off-screen assist field, whose value is mirrored to the server by the same
 * diff and emptied once nothing composes in it. Chords on non-Latin layouts
 * resolve from the physical key position, and a chord whose modifier keydown
 * never reached the server is sent self-contained, wrapped in the missing
 * modifiers. macOS Command is remapped onto Control, and Windows defers a
 * ControlLeft keydown briefly to tell AltGr apart.
 *
 * Pointer: absolute positions map through the presenting sink (the canvas or
 * `<video>` box) where the stream has a fixed size, and through the element's
 * window math otherwise; motion goes out as it arrives, from
 * `pointerrawupdate` where the engine fires it, no closer together than
 * `MOTION_SEND_INTERVAL_MS` apart.
 * Under pointer lock the payload is a relative delta, scaled to server pixels
 * and quantized with a carried remainder. Gaming mode is document fullscreen
 * plus pointer and keyboard lock. Touch is direct (tap, drag, long-press right
 * click, two-finger scroll and pinch) or a trackpad emulation, and where the
 * session has a touchscreen, direct touch is its contacts instead. Wheel events are
 * classified as discrete wheel or trackpad and accumulated in fractional
 * notches so no distance is lost; a macOS wheel, whose deltas the system
 * accelerates past any notch size, is one notch a detent (`_isDetentWheel`),
 * and a WebKitGTK wheel, whose notch shrinks with the view, goes by the
 * notches it reports (`_webKitGtkWheelNotches`).
 * A pinch, on the touchscreen or a touchpad,
 * reaches the session as Ctrl+wheel. The server-drawn cursor is painted on a
 * page canvas or applied as a CSS cursor; in trackpad mode the canvas is drawn
 * where the server echoes the pointer, moved on by the deltas sent since
 * (`onPointerEcho`).
 *
 * Wire messages: `kd,<keysym>`, `ku,<keysym>`, `kh,<keysym>,...`, `kr`;
 * `m,<x>,<y>,<mask>,<magnitude>` (absolute) and
 * `m2,<dx>,<dy>,<mask>,<magnitude>` (relative; scroll pulses ride mask bits
 * 3 to 7); `p,<0|1>` and `SET_NATIVE_CURSOR_RENDERING,<0|1>` on pointer lock
 * changes, the latter also where trackpad mode gets no pointer echo; `js,c`,
 * `js,d`, `js,b`, `js,a`, and `js,h` for gamepads, whose
 * rumble comes back as the system action `rumble,<slot>,<strong>,<weak>,<ms>`
 * (`rumble`), and the light bar's color as `light,<slot>,<red>,<green>,<blue>`
 * (`gamepadLight`); `_pointer_echo,<0|1>` in trackpad mode, answered by the system
 * action `pointer,<display>,<x>,<y>,<scale>,<seq>` or `pointer,none`; from a session
 * that shows another machine, `machine_pointer,<x>,<y>` where that machine moved
 * its pointer itself, or `machine_pointer,none` (`onMachinePointer`);
 * where the session takes a page's fingers as contacts (`setTouch`),
 * `tc,<flags>,<finger>,<x>,<y>,...`, every finger that is down each time;
 * where the session takes a touchpad's scroll as a finger's, `sf,<dx>,<dy>`
 * in stream pixels and `sfe` at its end (`setFingerScroll`); and, from a
 * session that knows the focused text field's caret, the system action
 * `caret,<display>,<x>,<y>,<w>,<h>` or `caret,none` (`onCaret`).
 * @module
 */

import { GamepadManager } from './gamepad.ts';
import { Queue, isApplePlatform, isMacDesktop } from './util.ts';
import { readLayoutKeys } from './keyboard-layout.ts';
import { anewCanvas, isLost2d, mendLostCanvas } from './lost-canvas.ts';
import { elementByTag, isElement, isRecord, isTag, nodeOr } from './narrow.ts';

/** One relative move sent past the last pointer echo: its sequence number and its deltas. */
type EchoDelta = [seq: number, dx: number, dy: number];

/** The mapping from the stream element's client box to its frame (`Input._windowMath`). */
interface PointerMath {
    /** Frame pixels per client pixel across. */
    mouseMultiX: number;
    /** Frame pixels per client pixel down. */
    mouseMultiY: number;
    /** Letterbox inset of the picture from the element's left edge. */
    mouseOffsetX: number;
    /** Letterbox inset of the picture from the element's top edge. */
    mouseOffsetY: number;
    /** The element's left edge in client coordinates. */
    elementClientX: number;
    /** The element's top edge in client coordinates. */
    elementClientY: number;
    /** The element's layout width. */
    frameW: number;
    /** The element's layout height. */
    frameH: number;
}

/** One display of the extended desktop, as `Input.setDisplayLayouts` keeps it. */
interface LayoutRect {
    /** Left edge in remote pixels. */
    x: number;
    /** Top edge in remote pixels. */
    y: number;
    /** Width in remote pixels. */
    w: number;
    /** Height in remote pixels. */
    h: number;
    /** The owning page's CSS-to-remote scale, 0 where unknown. */
    scale: number;
    /** Left edge of the page's stream box on the desktop. */
    originX: number;
    /** Top edge of the page's stream box on the desktop. */
    originY: number;
    /** Remote pixels per desktop pixel across, 0 where the page published no box. */
    scaleX: number;
    /** Remote pixels per desktop pixel down, 0 where the page published no box. */
    scaleY: number;
    /** Whether a held drag may cross onto this display's stream box. */
    crossable?: boolean;
}

/** The displays of the extended desktop as the server publishes them, by display id; a page that published no stream box leaves those members out. */
export type DisplayLayouts = Record<string, Pick<LayoutRect, 'x' | 'y' | 'w' | 'h'> & Partial<LayoutRect>>;

/** The extended-desktop layout a held drag is mapped through. */
interface DisplayLayout {
    /** This page's display. */
    own: LayoutRect;
    /** Every display, this page's included. */
    rects: LayoutRect[];
    /** `own.x` as first published. */
    ownX: number;
    /** `own.y` as first published. */
    ownY: number;
    /** `own.w` as first published. */
    ownW: number;
    /** `own.h` as first published. */
    ownH: number;
}

/** A shortcut chord that arrived mid-composition (`Input._pendingChord`). */
interface PendingChord {
    /** Base-level keysym of the chord key. */
    keysym: number;
    /** Whether Control was held. */
    ctrl: boolean;
    /** Whether Alt was held. */
    alt: boolean;
    /** Whether Meta was held. */
    meta: boolean;
    /** Whether Shift was held. */
    shift: boolean;
    /** When the chord arrived (`performance.now()`). */
    at: number;
}

/**
 * The last key pressed, autorepeats aside (`Input._newestKey`): the one key
 * the OS autorepeats.
 */
interface NewestKey {
    /** Physical `event.code`. */
    code: string;
    /** When it went down (`event.timeStamp`). */
    down: number;
    /** Whether a trusted event pressed it; a press the page constructed never autorepeats. */
    trusted: boolean;
    /** When it last autorepeated, or null before its first autorepeat. */
    repeat: number | null;
    /** The shortcut modifiers (any but Shift) held server-side when it went down, while it is held as their chord key; else null. */
    owners: Set<string> | null;
    /** Armed while those modifiers are up and no autorepeat has yet shown the key still held (`Input._doubtChordKey`). */
    doubt: ReturnType<typeof setTimeout> | null;
}

/** The OS autorepeat a session has shown (`Input._keyRepeat`), in milliseconds. */
interface KeyRepeat {
    /** Whether a writing-system key (`WRITING_KEY_CODE`) autorepeated with no Control, Alt or Meta held. */
    writing: boolean;
    /** Whether any other key autorepeated with no Control, Alt or Meta held. */
    other: boolean;
    /** The longest first-repeat delay measured, or null before one. */
    delay: number | null;
    /** The longest gap between two autorepeats measured, or null before one. */
    interval: number | null;
}

/** A finger on the screen in touch mode (`Input._activeTouches`). */
interface ActiveTouch {
    /** Client X where the finger landed. */
    startX: number;
    /** Client Y where the finger landed. */
    startY: number;
    /** Client X where the finger is. */
    currentX: number;
    /** Client Y where the finger is. */
    currentY: number;
    /** When the finger landed (`Date.now()`). */
    startTime: number;
    /** The touch's identifier. */
    identifier: number;
    /** Whether the finger's long press already fired. */
    longPressCompleted: boolean;
    /** Whether another finger was down while this one was. */
    shared?: boolean;
}

/** A finger on the screen in trackpad mode (`Input._trackpadTouches`). */
interface TrackpadTouch {
    /** The touch's identifier. */
    id: number;
    /** Event time the finger landed. */
    startT: number;
    /** Client X where the finger landed. */
    startX: number;
    /** Client Y where the finger landed. */
    startY: number;
    /** Client X the finger last reported. */
    lastX: number;
    /** Client Y the finger last reported. */
    lastY: number;
    /** Event time of the last report. */
    lastT: number;
    /** Smoothed finger speed, null until two reports. */
    speed: number | null;
    /** Whether the finger traveled past the tap threshold. */
    moved: boolean;
}

/** The two-finger gesture in progress (`Input._twoFingerStart`). */
interface TwoFingerGesture {
    /** Midpoint X of the fingers, in client coordinates. */
    x: number;
    /** Midpoint Y of the fingers. */
    y: number;
    /** Midpoint X where the gesture began. */
    x0: number;
    /** Midpoint Y where the gesture began. */
    y0: number;
    /** Distance between the fingers. */
    span: number;
    /** Distance between the fingers where the gesture began. */
    span0: number;
    /** What the gesture turned out to be, null until the fingers moved. */
    kind: 'pinch' | 'scroll' | null;
    /** Whether the pointer goes to the midpoint once the gesture is one: on a touchscreen, not a trackpad. */
    place: boolean;
    /** The axis a scroll is held to, null until it is one. */
    rail: 'x' | 'y' | 'xy' | null;
    /** Horizontal scroll travel not yet sent as notches. */
    accX: number;
    /** Vertical scroll travel not yet sent as notches. */
    accY: number;
    /** Fraction of a zoom notch carried. */
    zoom: number;
}

/** A key or pointer event read for the modifiers it reports held; a pointer event carries no key fields. */
type ModifierEvent = KeyboardEvent | (MouseEvent & { isComposing?: undefined; keyCode?: undefined; key?: undefined });

/** A mouse or pointer event as the button and motion handler reads it; a mouse event predicts nothing. */
type ButtonMotionEvent = PointerEvent | (MouseEvent & { getPredictedEvents?: undefined });

/**
 * The stream pixel shown on the device pixel that starts at a position. An
 * enlarged picture on a dense page, and any picture on a page zoomed by a
 * pinch, which leaves `devicePixelRatio` alone, spreads a stream pixel over
 * several device pixels, so the middle of the device pixel decides; elsewhere
 * it is the nearest one.
 * @param at Stream pixels from the picture's start, unrounded.
 * @param scale Stream pixels per CSS pixel.
 * @returns The pixel, not held to the stream's size.
 */
function _streamPixel(at: number, scale: number): number {
    const dpr = window.devicePixelRatio * (window.visualViewport?.scale ?? 1);
    return dpr > 1 && scale < dpr ? Math.floor(at + scale / dpr / 2) : Math.round(at);
}

/** One listener `addListener` registered, as `removeListeners` takes it back. */
type ListenerRecord = [target: EventTarget, name: string, listener: EventListener, options: AddEventListenerOptions];

/** The position a pointer or a touch point reports. */
interface PointerPosition {
    /** X in client coordinates. */
    clientX: number;
    /** Y in client coordinates. */
    clientY: number;
    /** X on the screen, where the source reports one. */
    screenX?: number;
    /** Y on the screen, where the source reports one. */
    screenY?: number;
}

/** CSS class on elements (and their descendants) whose input stays native. */
const WHITELIST_CLASS = 'allow-native-input';
/** CSS class on a dashboard's elements the menu hotkey folds away, for as long as it would. */
const FOLDS_ON_HOTKEY_CLASS = 'folds-on-hotkey';

/**
 * Shortest spacing of two pointer motion messages, in milliseconds. Motion
 * arriving sooner waits out the rest of it, the newest position replacing an
 * older one and deltas summing, so a 1000 Hz mouse sends at most 500 messages
 * a second while a 500 Hz or slower device's every sample goes out the moment
 * it arrives. A wider spacing would halve the messages again, but each held
 * sample would wait longer on a timer the engine may run late, and that wait
 * reaches the photon.
 */
const MOTION_SEND_INTERVAL_MS = 2;

/**
 * Bytes the motion path's transport may hold unsent before motion goes back
 * to one message per animation frame: past it the link is not draining, and
 * each further message only queues behind what it holds.
 */
const MOTION_BACKLOG_BYTES = 16 * 1024;
/** The id the on-screen touch gamepad (web/universal-touch-gamepad) gives its pad, whose motion is the device's. */
export const TOUCH_GAMEPAD_ID = 'Universal Touch Gamepad';

/**
 * Animation frames gaming mode's pointer lock waits at most for the engine to
 * place the fullscreen viewport (`Input._viewportSettled`) before asking anyway.
 */
// How long gaming mode's fullscreen waits on a pointer lock request that has not settled (`_lockOnGesture`).
const LOCK_GESTURE_WAIT_MS = 300;
const LOCK_SETTLE_FRAMES = 30;

/**
 * How long a trackpad tap holds the button it pressed before releasing it, in
 * milliseconds: libinput's tap timeout. A touch landing sooner takes the held
 * button over as a drag, or makes a double click if it lifts without moving.
 */
const TRACKPAD_TAP_HOLD_MS = 180;

/**
 * How long the finger left over from a multi-finger trackpad gesture is kept
 * from moving the pointer, in milliseconds: fingers never lift together, and
 * the last one rolls as it leaves.
 */
const TRACKPAD_HANDOFF_MS = 200;

/**
 * How long a finger rests without moving before it is a long press, in
 * milliseconds: a right click in either touch mode.
 */
const LONG_PRESS_MS = 750;

/** How far a long press may drift and still right-click, squared, in CSS pixels. */
const LONG_PRESS_MAX_MOVEMENT_SQ = 15 * 15;

/**
 * The last stretch of a long press, in milliseconds, that its timer waits out
 * once more whenever it ran late, and how late that wait may run and still
 * right-click (`Input._armLongPress`).
 */
const LONG_PRESS_SETTLE_MS = 50;

/**
 * How often a page with fingers down says them again, in milliseconds: the
 * server takes away the fingers of a page it has not heard of for 2 s
 * (`PAGE_STALE` in `crates/selkies/src/input/touch.rs`).
 */
const FINGERS_REPEAT_MS = 500;

/**
 * Trackpad pointer acceleration, on the finger's speed in CSS pixels per
 * millisecond, which does not depend on how often the digitizer reports:
 * travel at up to TRACKPAD_ACCEL_SLOW goes out as it is, for aiming, and the
 * gain rises smoothly to TRACKPAD_ACCEL_MAX by TRACKPAD_ACCEL_FAST, so a flick
 * crosses the desktop (`trackpadGain`); `Input.trackpadSpeed` scales it all.
 */
const TRACKPAD_ACCEL_SLOW = 0.15;
const TRACKPAD_ACCEL_FAST = 1.2;
const TRACKPAD_ACCEL_MAX = 3;

/** Time constant, in milliseconds, over which a trackpad finger's speed is smoothed. */
const TRACKPAD_SPEED_TAU_MS = 25;

/** The range `Input.setTrackpadSpeed` takes. */
const TRACKPAD_SPEED_MIN = 0.25;
const TRACKPAD_SPEED_MAX = 4;

/**
 * The smallest pixel delta a wheel notch reports: a smaller one is a
 * touchpad's (`_isDiscreteWheel`, `_isFingerScroll`).
 */
const WHEEL_NOTCH_MIN_PX = 80;

/**
 * Lines in a wheel notch where no whole-line delta has given one yet: Gecko's
 * notch, which a high-resolution wheel reports in fractions of a line. Gecko
 * doubles a wheel's lines where its system scroll override is on by default
 * (`mousewheel.system_scroll_override`, factor 200 on GTK and Windows), so a
 * notch there is twice this (`_geckoLinesPerNotch`).
 */
const WHEEL_LINES_PER_NOTCH = 3;

/** Pixels Blink and WebKit report for a line a macOS wheel turned (`_isDetentWheel`). */
const MAC_WHEEL_LINE_PX = 40;

/**
 * Blink's pixels for a wheel notch on Linux, which a high-resolution wheel
 * reports in whole steps of `BLINK_WHEEL_STEP_PX` (`_isBlinkWheelStep`).
 */
const BLINK_LINUX_NOTCH_PX = 120;

/** The finest step Blink on Linux is taken to report a wheel in: an eighth of its notch. */
const BLINK_WHEEL_STEP_PX = 15;

/**
 * How far from whole a count of Blink's wheel steps may be. At a fractional
 * scale Blink divides a whole step by the scale with rounding, so 15 px comes
 * as 15.000000357627878 at 167 %. A touchpad's fractions are far larger.
 */
const BLINK_WHEEL_STEP_TOLERANCE = 1e-4;

/** The legacy `wheelDelta` of one wheel notch (`_webKitGtkWheelNotches`). */
const LEGACY_WHEEL_DELTA_PER_NOTCH = 120;

/**
 * Page pixels the session reads as one axis unit of a finger's scroll
 * (pixelflux's `FINGER_PX_PER_AXIS`): Blink's on Linux, where 10 units are a
 * wheel step of 120 px.
 */
const FINGER_PX_PER_AXIS = 12;

/**
 * Page pixels a Linux engine other than Blink scrolls a touchpad's axis unit:
 * Gecko takes GTK's tenth of it at `apz.gtk.pangesture.pixel_delta_mode_multiplier`
 * (40), and WebKitGTK scales GTK 4's unit by 2.5 and GTK 3's tenth by 40
 * (`_fingerAxisScale`).
 */
const GECKO_GTK_PX_PER_AXIS = 4;
const WEBKIT_GTK4_PX_PER_AXIS = 2.5;
const WEBKIT_GTK3_PX_PER_AXIS = 4;

/**
 * How long a touchpad's scroll may pause before it counts as ended (`sfe`), in
 * milliseconds: the page sees no lift, and a moving finger, or the client's own
 * momentum after one, sends its next wheel event within a frame or two. Past
 * the 150 ms GTK 4 takes a fling's velocity over, so a toolkit adds no fling to
 * that momentum, nor to a finger held still or a wheel taken for a touchpad.
 * A stroke on Linux that stops while fast ends sooner (`FLICK_END_MS`).
 */
const FINGER_SCROLL_END_MS = 200;

/**
 * How soon a touchpad's stroke ends after an event moving at `FLICK_SPEED_PX_PER_MS` or more,
 * on Linux, in milliseconds: a finger lifted while still moving, a flick, whose momentum the
 * toolkits in the session add from the speed they last saw only if the stroke ends inside the
 * 150 ms GTK takes a fling's velocity over and Chromium's 200 ms fling timeout. The page there
 * is handed no momentum of the host's (`_fingerEndMs`). Three frames, so one late event does not
 * end a stroke under way.
 */
const FLICK_END_MS = 50;

/** The speed, in Blink's page pixels per millisecond, from which an event is a flick's (`FLICK_END_MS`). */
const FLICK_SPEED_PX_PER_MS = 1;

/** The interval an event's speed is read over where the one before it gave none: a frame at 60 Hz. */
const FLICK_INTERVAL_MIN_MS = 16;

/**
 * The line, in CSS pixels, the overlay's caret spans around the last click on
 * the stream (`_anchorComposition`): the host's IME opens its candidates under
 * the caret, so they land under the remote text field clicked into.
 */
const COMPOSITION_LINE_PX = 24;

/** The smallest and the largest text, in CSS pixels, of the box a preedit is shown in (`_showCompositionBox`). */
const COMPOSITION_FONT_PX = [13, 17] as const;

/**
 * Slack, in milliseconds, past the time a held key's next autorepeat is due
 * before a chord key that gave none is let go (`Input._doubtChordKey`).
 */
const KEY_REPEAT_SLACK_MS = 50;

/**
 * The first-repeat delay assumed before the session has measured one, in
 * milliseconds: the longest Windows offers. Erring long keeps a held key held.
 */
const KEY_REPEAT_DELAY_FALLBACK_MS = 1000;

/**
 * Longest first-repeat delay or autorepeat interval taken as a measurement,
 * in milliseconds: the longest any OS offers. A longer gap is a stall, not
 * the OS's timing.
 */
const KEY_REPEAT_SAMPLE_MAX_MS = 2000;

/**
 * The writing-system keys of the UI Events code set: letters, digits and
 * punctuation. An OS can withhold autorepeat from these alone, as macOS's
 * press-and-hold accent menu does while every other key repeats.
 */
const WRITING_KEY_CODE = /^(Key[A-Z]|Digit[0-9]|Backquote|Backslash|BracketLeft|BracketRight|Comma|Equal|IntlBackslash|IntlRo|IntlYen|Minus|Period|Quote|Semicolon|Slash)$/;

/**
 * How long trackpad mode waits for the server's first pointer echo before it
 * has the cursor composited into the video instead, in milliseconds: a server
 * without the echo never answers.
 */
const POINTER_ECHO_WAIT_MS = 2000;

/**
 * Deltas trackpad mode keeps past the last echo at most; older ones are
 * counted into it, so a server that stops echoing, or has not echoed yet,
 * costs no memory.
 */
const POINTER_ECHO_DELTAS_MAX = 256;

/**
 * The trackpad's gain at a finger speed: 1, rising along a smoothstep to
 * TRACKPAD_ACCEL_MAX between TRACKPAD_ACCEL_SLOW and TRACKPAD_ACCEL_FAST.
 * @param speed CSS pixels per millisecond.
 * @returns
 */
function trackpadGain(speed: number): number {
    const t = Math.min(1, Math.max(0,
        (speed - TRACKPAD_ACCEL_SLOW) / (TRACKPAD_ACCEL_FAST - TRACKPAD_ACCEL_SLOW)));
    return 1 + (TRACKPAD_ACCEL_MAX - 1) * t * t * (3 - 2 * t);
}

/** The server's verdict on this client: its role, and the gamepad slot or slots its token holds. */
export interface RoleVerdict {
    role: string;
    slot?: number | number[] | null;
    /** Set where the page came to control the session and watches, every place for that being taken. */
    limited?: boolean;
}

/**
 * Whether a parsed server verdict is a role verdict.
 * @param value What the verdict parsed to.
 * @returns True where it names a role, and a slot only as a number or numbers.
 */
export function isRoleVerdict(value: unknown): value is RoleVerdict {
    if (!isRecord(value) || typeof value.role !== 'string') return false;
    const { slot, limited } = value;
    if (limited !== undefined && typeof limited !== 'boolean') return false;
    return slot === undefined || slot === null || typeof slot === 'number'
        || (Array.isArray(slot) && slot.every((s: unknown): boolean => typeof s === 'number'));
}

/**
 * The one-based gamepad slots a server verdict's `slot` names, in the order the
 * client's pads take them: one number, a list of them (a token holding
 * several), or none. A slot written as a numeric string names the same slot.
 * @param slot
 * @returns
 */
export function slotList(slot: number | string | Array<number | string> | null | undefined): number[] | null {
    const named = Array.isArray(slot) ? slot : (slot === null || slot === undefined ? [] : [slot]);
    const slots = named.map(Number).filter((s: number): boolean => Number.isInteger(s) && s >= 1);
    return slots.length ? slots : null;
}

/**
 * The zero-based input target of the first slot a server verdict's `slot`
 * names, which is what a page without assigned slots drives its pad on.
 * @param slot One slot, a list of them, or none.
 * @returns The target, or undefined where the verdict names no slot.
 */
export function slotPlayerIndex(slot: number | number[] | null | undefined): number | undefined {
    const first = Array.isArray(slot) ? slot[0] : slot;
    return (first !== null && first !== undefined && first > 0) ? first - 1 : undefined;
}

/** Finger travel, in CSS pixels, that one wheel notch of a two-finger scroll stands for. */
const TOUCH_SCROLL_NOTCH_PX = 50;

/**
 * Finger travel, in CSS pixels, after which a two-finger gesture is a scroll
 * or a pinch, and a scroll keeps to the axis it is mostly along.
 */
const TWO_FINGER_SLOP_PX = 10;

/**
 * Change of scale one Ctrl+wheel notch of a pinch stands for, as a ratio: a
 * pinch that doubles the spread of the fingers is five notches, about what a
 * desktop application zooms by for a doubling.
 */
const PINCH_NOTCH_RATIO = 1.14;

/**
 * How long the Control a pinch holds outlives its last notch, in ms. A
 * touchpad pinch reaches a page as Ctrl+wheel steps with no end it can see,
 * so its Control is let go once the steps stop; a touchscreen pinch lets go
 * as its fingers lift.
 */
const ZOOM_CONTROL_IDLE_MS = 200;

/** The `_keyDownList` entry of the Control a pinch holds, a code no key has. */
const ZOOM_CONTROL_CODE = 'ZoomControl';

/** The `_keyDownList` entry of the Alt a pointer press or drag holds, a code no key has. */
const POINTER_ALT_CODE = 'PointerAlt';

/**
 * Largest pixel `deltaY` of one wheel event that is taken as a step of a
 * touchpad pinch rather than a wheel notch turned under a Control the page
 * never saw: Chromium sends a pinch as -100 ln(scale) per step, under 40 for
 * any step short of half again the scale, and a wheel notch is 48 or more.
 */
const PINCH_STEP_MAX_PX = 40;

/**
 * The samples a pointer event reports, oldest first: those it coalesced, its
 * own the last of them, or the event itself where the engine lists none.
 * @param event
 * @returns
 */
function _samplesOf(event: PointerEvent): PointerEvent[] {
    const samples = typeof event.getCoalescedEvents === 'function' ? event.getCoalescedEvents() : [];
    return samples.length > 0 ? samples : [event];
}

/**
 * The events without those of one event's pointer that are older than it.
 * @param events
 * @param than
 * @returns
 */
function _dropOlder(events: PointerEvent[], than: PointerEvent): PointerEvent[] {
    return events.length === 0 ? events : events.filter((event: PointerEvent): boolean =>
        event.pointerId !== than.pointerId || event.timeStamp >= than.timeStamp);
}

/**
 * A `MouseEvent.buttons` bitmask in the wire's numbering, which counts buttons
 * the way `MouseEvent.button` does. The two orders disagree on the middle and
 * secondary buttons alone, so those two bits swap and the rest pass through.
 * @param buttons
 * @returns
 */
function _wireButtons(buttons: number): number {
    return (buttons & ~0x6) | ((buttons & 0x2) << 1) | ((buttons & 0x4) >> 1);
}

/**
 * Whether a press is the one macOS takes for a right click: the primary button
 * of a mouse or trackpad with Control and no other modifier held. Blink and
 * WebKit report it as the primary button, Gecko as the secondary while
 * `buttons` holds the primary alone (`Input._pressedButton`). A pen's press
 * is not one, and neither is Control+Shift+click, the pointer lock chord.
 * @param event
 * @returns
 */
function _isMacControlClick(event: MouseEvent): boolean {
    if (!event.ctrlKey || event.shiftKey || event.altKey || event.metaKey) return false;
    if ('pointerType' in event && event.pointerType !== 'mouse') return false;
    if (event.button === 2) return (event.buttons & 0x3) === 0x1;
    return event.button === 0;
}

/** Physical code to `getModifierState()` name, for every modifier tracked in `_keyDownList`. */
const MODIFIER_STATE_BY_CODE: Record<string, string> = {
    ShiftLeft: 'Shift', ShiftRight: 'Shift',
    ControlLeft: 'Control', ControlRight: 'Control',
    AltLeft: 'Alt', AltRight: 'Alt',
    MetaLeft: 'Meta', MetaRight: 'Meta',
};

/**
 * Whether the event still reports the key an Alt-position code sits on. That
 * key answers to `AltGraph` where the layout puts a level-3 shift on it and to
 * `Alt` where the engine reports the key itself, and no engine reports both
 * everywhere -- Gecko names macOS Option both ways, Blink only `Alt`, a PC
 * AltGr only `AltGraph` -- so either name keeps it held.
 * @param event
 * @returns
 */
function _altPositionHeld(event: KeyboardEvent | MouseEvent): boolean {
    return !!event.altKey || (typeof event.getModifierState === 'function' &&
                              event.getModifierState('AltGraph'));
}

/**
 * Whether the event reports one modifier state as active.
 * @param event
 * @param [state] A `getModifierState()` name; absent reports nothing.
 * @returns
 */
function _modifierStateHeld(event: KeyboardEvent | MouseEvent, state: string): boolean {
    if (!state) return false;
    return state === 'Alt' ? _altPositionHeld(event) : event.getModifierState(state);
}

/**
 * Whether a key value is a character rather than the name of a key.
 * @param key
 * @returns
 */
function _isCharacterKey(key: string): boolean {
    if (typeof key !== 'string' || [...key].length !== 1) return false;
    const cp = key.codePointAt(0)!;
    return cp >= 0x20 && cp !== 0x7f;
}

/**
 * Whether the platform's own key remaps apply to this event. They describe
 * physical keys, so an event the page constructed -- a soft keyboard naming
 * the modifier it wants held on the server -- is taken at its word instead. A
 * clipboard replay re-dispatches a real keydown once the transfer it waited on
 * settles (`lib/clipboard-sync.ts`), so it is still the physical key.
 * @param event
 * @returns
 */
function _isPhysicalKey(event: KeyboardEvent): boolean {
    return event.isTrusted !== false || event.__selkiesClipReplay === true;
}

/** X11 keysym values by name. */
const KeyTable = {
    XK_VoidSymbol:                  0xffffff,
    XK_BackSpace:                   0xff08,
    XK_Tab:                         0xff09,
    XK_Linefeed:                    0xff0a,
    XK_Clear:                       0xff0b,
    XK_Return:                      0xff0d,
    XK_Pause:                       0xff13,
    XK_Scroll_Lock:                 0xff14,
    XK_Sys_Req:                     0xff15,
    XK_Escape:                      0xff1b,
    XK_Delete:                      0xffff,
    XK_Multi_key:                   0xff20,
    XK_Codeinput:                   0xff37,
    XK_SingleCandidate:             0xff3c,
    XK_MultipleCandidate:           0xff3d,
    XK_PreviousCandidate:           0xff3e,
    XK_Kanji:                       0xff21,
    XK_Muhenkan:                    0xff22,
    XK_Henkan_Mode:                 0xff23,
    XK_Henkan:                      0xff23,
    XK_Romaji:                      0xff24,
    XK_Hiragana:                    0xff25,
    XK_Katakana:                    0xff26,
    XK_Hiragana_Katakana:           0xff27,
    XK_Zenkaku:                     0xff28,
    XK_Hankaku:                     0xff29,
    XK_Zenkaku_Hankaku:             0xff2a,
    XK_Touroku:                     0xff2b,
    XK_Massyo:                      0xff2c,
    XK_Kana_Lock:                   0xff2d,
    XK_Kana_Shift:                  0xff2e,
    XK_Eisu_Shift:                  0xff2f,
    XK_Eisu_toggle:                 0xff30,
    XK_Kanji_Bangou:                0xff37,
    XK_Zen_Koho:                    0xff3d,
    XK_Mae_Koho:                    0xff3e,
    XK_Home:                        0xff50,
    XK_Left:                        0xff51,
    XK_Up:                          0xff52,
    XK_Right:                       0xff53,
    XK_Down:                        0xff54,
    XK_Prior:                       0xff55,
    XK_Page_Up:                     0xff55,
    XK_Next:                        0xff56,
    XK_Page_Down:                   0xff56,
    XK_End:                         0xff57,
    XK_Begin:                       0xff58,
    XK_Select:                      0xff60,
    XK_Print:                       0xff61,
    XK_Execute:                     0xff62,
    XK_Insert:                      0xff63,
    XK_Undo:                        0xff65,
    XK_Redo:                        0xff66,
    XK_Menu:                        0xff67,
    XK_Find:                        0xff68,
    XK_Cancel:                      0xff69,
    XK_Help:                        0xff6a,
    XK_Break:                       0xff6b,
    XK_Mode_switch:                 0xff7e,
    XK_script_switch:               0xff7e,
    XK_Num_Lock:                    0xff7f,
    XK_KP_Space:                    0xff80,
    XK_KP_Tab:                      0xff89,
    XK_KP_Enter:                    0xff8d,
    XK_KP_F1:                       0xff91,
    XK_KP_F2:                       0xff92,
    XK_KP_F3:                       0xff93,
    XK_KP_F4:                       0xff94,
    XK_KP_Home:                     0xff95,
    XK_KP_Left:                     0xff96,
    XK_KP_Up:                       0xff97,
    XK_KP_Right:                    0xff98,
    XK_KP_Down:                     0xff99,
    XK_KP_Prior:                    0xff9a,
    XK_KP_Page_Up:                  0xff9a,
    XK_KP_Next:                     0xff9b,
    XK_KP_Page_Down:                0xff9b,
    XK_KP_End:                      0xff9c,
    XK_KP_Begin:                    0xff9d,
    XK_KP_Insert:                   0xff9e,
    XK_KP_Delete:                   0xff9f,
    XK_KP_Equal:                    0xffbd,
    XK_KP_Multiply:                 0xffaa,
    XK_KP_Add:                      0xffab,
    XK_KP_Separator:                0xffac,
    XK_KP_Subtract:                 0xffad,
    XK_KP_Decimal:                  0xffae,
    XK_KP_Divide:                   0xffaf,
    XK_KP_0:                        0xffb0,
    XK_KP_1:                        0xffb1,
    XK_KP_2:                        0xffb2,
    XK_KP_3:                        0xffb3,
    XK_KP_4:                        0xffb4,
    XK_KP_5:                        0xffb5,
    XK_KP_6:                        0xffb6,
    XK_KP_7:                        0xffb7,
    XK_KP_8:                        0xffb8,
    XK_KP_9:                        0xffb9,
    XK_F1:                          0xffbe,
    XK_F2:                          0xffbf,
    XK_F3:                          0xffc0,
    XK_F4:                          0xffc1,
    XK_F5:                          0xffc2,
    XK_F6:                          0xffc3,
    XK_F7:                          0xffc4,
    XK_F8:                          0xffc5,
    XK_F9:                          0xffc6,
    XK_F10:                         0xffc7,
    XK_F11:                         0xffc8,
    XK_L1:                          0xffc8,
    XK_F12:                         0xffc9,
    XK_L2:                          0xffc9,
    XK_F13:                         0xffca,
    XK_L3:                          0xffca,
    XK_F14:                         0xffcb,
    XK_L4:                          0xffcb,
    XK_F15:                         0xffcc,
    XK_L5:                          0xffcc,
    XK_F16:                         0xffcd,
    XK_L6:                          0xffcd,
    XK_F17:                         0xffce,
    XK_L7:                          0xffce,
    XK_F18:                         0xffcf,
    XK_L8:                          0xffcf,
    XK_F19:                         0xffd0,
    XK_L9:                          0xffd0,
    XK_F20:                         0xffd1,
    XK_L10:                         0xffd1,
    XK_F21:                         0xffd2,
    XK_R1:                          0xffd2,
    XK_F22:                         0xffd3,
    XK_R2:                          0xffd3,
    XK_F23:                         0xffd4,
    XK_R3:                          0xffd4,
    XK_F24:                         0xffd5,
    XK_R4:                          0xffd5,
    XK_F25:                         0xffd6,
    XK_R5:                          0xffd6,
    XK_F26:                         0xffd7,
    XK_R6:                          0xffd7,
    XK_F27:                         0xffd8,
    XK_R7:                          0xffd8,
    XK_F28:                         0xffd9,
    XK_R8:                          0xffd9,
    XK_F29:                         0xffda,
    XK_R9:                          0xffda,
    XK_F30:                         0xffdb,
    XK_R10:                         0xffdb,
    XK_F31:                         0xffdc,
    XK_R11:                         0xffdc,
    XK_F32:                         0xffdd,
    XK_R12:                         0xffdd,
    XK_F33:                         0xffde,
    XK_R13:                         0xffde,
    XK_F34:                         0xffdf,
    XK_R14:                         0xffdf,
    XK_F35:                         0xffe0,
    XK_R15:                         0xffe0,
    XK_Shift_L:                     0xffe1,
    XK_Shift_R:                     0xffe2,
    XK_Control_L:                   0xffe3,
    XK_Control_R:                   0xffe4,
    XK_Caps_Lock:                   0xffe5,
    XK_Shift_Lock:                  0xffe6,
    XK_Meta_L:                      0xffe7,
    XK_Meta_R:                      0xffe8,
    XK_Alt_L:                       0xffe9,
    XK_Alt_R:                       0xffea,
    XK_Super_L:                     0xffeb,
    XK_Super_R:                     0xffec,
    XK_Hyper_L:                     0xffed,
    XK_Hyper_R:                     0xffee,
    XK_ISO_Level3_Shift:            0xfe03,
    XK_ISO_Next_Group:              0xfe08,
    XK_ISO_Prev_Group:              0xfe0a,
    XK_ISO_First_Group:             0xfe0c,
    XK_ISO_Last_Group:              0xfe0e,
    XK_space:                       0x0020,
    XK_exclam:                      0x0021,
    XK_quotedbl:                    0x0022,
    XK_numbersign:                  0x0023,
    XK_dollar:                      0x0024,
    XK_percent:                     0x0025,
    XK_ampersand:                   0x0026,
    XK_apostrophe:                  0x0027,
    XK_quoteright:                  0x0027,
    XK_parenleft:                   0x0028,
    XK_parenright:                  0x0029,
    XK_asterisk:                    0x002a,
    XK_plus:                        0x002b,
    XK_comma:                       0x002c,
    XK_minus:                       0x002d,
    XK_period:                      0x002e,
    XK_slash:                       0x002f,
    XK_0:                           0x0030,
    XK_1:                           0x0031,
    XK_2:                           0x0032,
    XK_3:                           0x0033,
    XK_4:                           0x0034,
    XK_5:                           0x0035,
    XK_6:                           0x0036,
    XK_7:                           0x0037,
    XK_8:                           0x0038,
    XK_9:                           0x0039,
    XK_colon:                       0x003a,
    XK_semicolon:                   0x003b,
    XK_less:                        0x003c,
    XK_equal:                       0x003d,
    XK_greater:                     0x003e,
    XK_question:                    0x003f,
    XK_at:                          0x0040,
    XK_A:                           0x0041,
    XK_B:                           0x0042,
    XK_C:                           0x0043,
    XK_D:                           0x0044,
    XK_E:                           0x0045,
    XK_F:                           0x0046,
    XK_G:                           0x0047,
    XK_H:                           0x0048,
    XK_I:                           0x0049,
    XK_J:                           0x004a,
    XK_K:                           0x004b,
    XK_L:                           0x004c,
    XK_M:                           0x004d,
    XK_N:                           0x004e,
    XK_O:                           0x004f,
    XK_P:                           0x0050,
    XK_Q:                           0x0051,
    XK_R:                           0x0052,
    XK_S:                           0x0053,
    XK_T:                           0x0054,
    XK_U:                           0x0055,
    XK_V:                           0x0056,
    XK_W:                           0x0057,
    XK_X:                           0x0058,
    XK_Y:                           0x0059,
    XK_Z:                           0x005a,
    XK_bracketleft:                 0x005b,
    XK_backslash:                   0x005c,
    XK_bracketright:                0x005d,
    XK_asciicircum:                 0x005e,
    XK_underscore:                  0x005f,
    XK_grave:                       0x0060,
    XK_quoteleft:                   0x0060,
    XK_a:                           0x0061,
    XK_b:                           0x0062,
    XK_c:                           0x0063,
    XK_d:                           0x0064,
    XK_e:                           0x0065,
    XK_f:                           0x0066,
    XK_g:                           0x0067,
    XK_h:                           0x0068,
    XK_i:                           0x0069,
    XK_j:                           0x006a,
    XK_k:                           0x006b,
    XK_l:                           0x006c,
    XK_m:                           0x006d,
    XK_n:                           0x006e,
    XK_o:                           0x006f,
    XK_p:                           0x0070,
    XK_q:                           0x0071,
    XK_r:                           0x0072,
    XK_s:                           0x0073,
    XK_t:                           0x0074,
    XK_u:                           0x0075,
    XK_v:                           0x0076,
    XK_w:                           0x0077,
    XK_x:                           0x0078,
    XK_y:                           0x0079,
    XK_z:                           0x007a,
    XK_braceleft:                   0x007b,
    XK_bar:                         0x007c,
    XK_braceright:                  0x007d,
    XK_asciitilde:                  0x007e,
    XK_nobreakspace:                0x00a0,
    XK_exclamdown:                  0x00a1,
    XK_cent:                        0x00a2,
    XK_sterling:                    0x00a3,
    XK_currency:                    0x00a4,
    XK_yen:                         0x00a5,
    XK_brokenbar:                   0x00a6,
    XK_section:                     0x00a7,
    XK_diaeresis:                   0x00a8,
    XK_copyright:                   0x00a9,
    XK_ordfeminine:                 0x00aa,
    XK_guillemotleft:               0x00ab,
    XK_notsign:                     0x00ac,
    XK_hyphen:                      0x00ad,
    XK_registered:                  0x00ae,
    XK_macron:                      0x00af,
    XK_degree:                      0x00b0,
    XK_plusminus:                   0x00b1,
    XK_twosuperior:                 0x00b2,
    XK_threesuperior:               0x00b3,
    XK_acute:                       0x00b4,
    XK_mu:                          0x00b5,
    XK_paragraph:                   0x00b6,
    XK_periodcentered:              0x00b7,
    XK_cedilla:                     0x00b8,
    XK_onesuperior:                 0x00b9,
    XK_masculine:                   0x00ba,
    XK_guillemotright:              0x00bb,
    XK_onequarter:                  0x00bc,
    XK_onehalf:                     0x00bd,
    XK_threequarters:               0x00be,
    XK_questiondown:                0x00bf,
    XK_Agrave:                      0x00c0,
    XK_Aacute:                      0x00c1,
    XK_Acircumflex:                 0x00c2,
    XK_Atilde:                      0x00c3,
    XK_Adiaeresis:                  0x00c4,
    XK_Aring:                       0x00c5,
    XK_AE:                          0x00c6,
    XK_Ccedilla:                    0x00c7,
    XK_Egrave:                      0x00c8,
    XK_Eacute:                      0x00c9,
    XK_Ecircumflex:                 0x00ca,
    XK_Ediaeresis:                  0x00cb,
    XK_Igrave:                      0x00cc,
    XK_Iacute:                      0x00cd,
    XK_Icircumflex:                 0x00ce,
    XK_Idiaeresis:                  0x00cf,
    XK_ETH:                         0x00d0,
    XK_Eth:                         0x00d0,
    XK_Ntilde:                      0x00d1,
    XK_Ograve:                      0x00d2,
    XK_Oacute:                      0x00d3,
    XK_Ocircumflex:                 0x00d4,
    XK_Otilde:                      0x00d5,
    XK_Odiaeresis:                  0x00d6,
    XK_multiply:                    0x00d7,
    XK_Oslash:                      0x00d8,
    XK_Ooblique:                    0x00d8,
    XK_Ugrave:                      0x00d9,
    XK_Uacute:                      0x00da,
    XK_Ucircumflex:                 0x00db,
    XK_Udiaeresis:                  0x00dc,
    XK_Yacute:                      0x00dd,
    XK_THORN:                       0x00de,
    XK_Thorn:                       0x00de,
    XK_ssharp:                      0x00df,
    XK_agrave:                      0x00e0,
    XK_aacute:                      0x00e1,
    XK_acircumflex:                 0x00e2,
    XK_atilde:                      0x00e3,
    XK_adiaeresis:                  0x00e4,
    XK_aring:                       0x00e5,
    XK_ae:                          0x00e6,
    XK_ccedilla:                    0x00e7,
    XK_egrave:                      0x00e8,
    XK_eacute:                      0x00e9,
    XK_ecircumflex:                 0x00ea,
    XK_ediaeresis:                  0x00eb,
    XK_igrave:                      0x00ec,
    XK_iacute:                      0x00ed,
    XK_icircumflex:                 0x00ee,
    XK_idiaeresis:                  0x00ef,
    XK_eth:                         0x00f0,
    XK_ntilde:                      0x00f1,
    XK_ograve:                      0x00f2,
    XK_oacute:                      0x00f3,
    XK_ocircumflex:                 0x00f4,
    XK_otilde:                      0x00f5,
    XK_odiaeresis:                  0x00f6,
    XK_division:                    0x00f7,
    XK_oslash:                      0x00f8,
    XK_ooblique:                    0x00f8,
    XK_ugrave:                      0x00f9,
    XK_uacute:                      0x00fa,
    XK_ucircumflex:                 0x00fb,
    XK_udiaeresis:                  0x00fc,
    XK_yacute:                      0x00fd,
    XK_thorn:                       0x00fe,
    XK_ydiaeresis:                  0x00ff,
    XK_Hangul:                      0xff31,
    XK_Hangul_Hanja:                0xff34,
    XK_Hangul_Jeonja:               0xff38,
    XF86XK_ModeLock:                0x1008FF01,
    XF86XK_MonBrightnessUp:         0x1008FF02,
    XF86XK_MonBrightnessDown:       0x1008FF03,
    XF86XK_KbdLightOnOff:           0x1008FF04,
    XF86XK_KbdBrightnessUp:         0x1008FF05,
    XF86XK_KbdBrightnessDown:       0x1008FF06,
    XF86XK_Standby:                 0x1008FF10,
    XF86XK_AudioLowerVolume:        0x1008FF11,
    XF86XK_AudioMute:               0x1008FF12,
    XF86XK_AudioRaiseVolume:        0x1008FF13,
    XF86XK_AudioPlay:               0x1008FF14,
    XF86XK_AudioStop:               0x1008FF15,
    XF86XK_AudioPrev:               0x1008FF16,
    XF86XK_AudioNext:               0x1008FF17,
    XF86XK_HomePage:                0x1008FF18,
    XF86XK_Mail:                    0x1008FF19,
    XF86XK_Start:                   0x1008FF1A,
    XF86XK_Search:                  0x1008FF1B,
    XF86XK_AudioRecord:             0x1008FF1C,
    XF86XK_Calculator:              0x1008FF1D,
    XF86XK_Memo:                    0x1008FF1E,
    XF86XK_ToDoList:                0x1008FF1F,
    XF86XK_Calendar:                0x1008FF20,
    XF86XK_PowerDown:               0x1008FF21,
    XF86XK_ContrastAdjust:          0x1008FF22,
    XF86XK_RockerUp:                0x1008FF23,
    XF86XK_RockerDown:              0x1008FF24,
    XF86XK_RockerEnter:             0x1008FF25,
    XF86XK_Back:                    0x1008FF26,
    XF86XK_Forward:                 0x1008FF27,
    XF86XK_Stop:                    0x1008FF28,
    XF86XK_Refresh:                 0x1008FF29,
    XF86XK_PowerOff:                0x1008FF2A,
    XF86XK_WakeUp:                  0x1008FF2B,
    XF86XK_Eject:                   0x1008FF2C,
    XF86XK_ScreenSaver:             0x1008FF2D,
    XF86XK_WWW:                     0x1008FF2E,
    XF86XK_Sleep:                   0x1008FF2F,
    XF86XK_Favorites:               0x1008FF30,
    XF86XK_AudioPause:              0x1008FF31,
    XF86XK_AudioMedia:              0x1008FF32,
    XF86XK_MyComputer:              0x1008FF33,
    XF86XK_VendorHome:              0x1008FF34,
    XF86XK_LightBulb:               0x1008FF35,
    XF86XK_Shop:                    0x1008FF36,
    XF86XK_History:                 0x1008FF37,
    XF86XK_OpenURL:                 0x1008FF38,
    XF86XK_AddFavorite:             0x1008FF39,
    XF86XK_HotLinks:                0x1008FF3A,
    XF86XK_BrightnessAdjust:        0x1008FF3B,
    XF86XK_Finance:                 0x1008FF3C,
    XF86XK_Community:               0x1008FF3D,
    XF86XK_AudioRewind:             0x1008FF3E,
    XF86XK_BackForward:             0x1008FF3F,
    XF86XK_Launch0:                 0x1008FF40,
    XF86XK_Launch1:                 0x1008FF41,
    XF86XK_Launch2:                 0x1008FF42,
    XF86XK_Launch3:                 0x1008FF43,
    XF86XK_Launch4:                 0x1008FF44,
    XF86XK_Launch5:                 0x1008FF45,
    XF86XK_Launch6:                 0x1008FF46,
    XF86XK_Launch7:                 0x1008FF47,
    XF86XK_Launch8:                 0x1008FF48,
    XF86XK_Launch9:                 0x1008FF49,
    XF86XK_LaunchA:                 0x1008FF4A,
    XF86XK_LaunchB:                 0x1008FF4B,
    XF86XK_LaunchC:                 0x1008FF4C,
    XF86XK_LaunchD:                 0x1008FF4D,
    XF86XK_LaunchE:                 0x1008FF4E,
    XF86XK_LaunchF:                 0x1008FF4F,
    XF86XK_ApplicationLeft:         0x1008FF50,
    XF86XK_ApplicationRight:        0x1008FF51,
    XF86XK_Book:                    0x1008FF52,
    XF86XK_CD:                      0x1008FF53,
    XF86XK_Calculater:              0x1008FF54,
    XF86XK_Clear:                   0x1008FF55,
    XF86XK_Close:                   0x1008FF56,
    XF86XK_Copy:                    0x1008FF57,
    XF86XK_Cut:                     0x1008FF58,
    XF86XK_Display:                 0x1008FF59,
    XF86XK_DOS:                     0x1008FF5A,
    XF86XK_Documents:               0x1008FF5B,
    XF86XK_Excel:                   0x1008FF5C,
    XF86XK_Explorer:                0x1008FF5D,
    XF86XK_Game:                    0x1008FF5E,
    XF86XK_Go:                      0x1008FF5F,
    XF86XK_iTouch:                  0x1008FF60,
    XF86XK_LogOff:                  0x1008FF61,
    XF86XK_Market:                  0x1008FF62,
    XF86XK_Meeting:                 0x1008FF63,
    XF86XK_MenuKB:                  0x1008FF65,
    XF86XK_MenuPB:                  0x1008FF66,
    XF86XK_MySites:                 0x1008FF67,
    XF86XK_New:                     0x1008FF68,
    XF86XK_News:                    0x1008FF69,
    XF86XK_OfficeHome:              0x1008FF6A,
    XF86XK_Open:                    0x1008FF6B,
    XF86XK_Option:                  0x1008FF6C,
    XF86XK_Paste:                   0x1008FF6D,
    XF86XK_Phone:                   0x1008FF6E,
    XF86XK_Q:                       0x1008FF70,
    XF86XK_Reply:                   0x1008FF72,
    XF86XK_Reload:                  0x1008FF73,
    XF86XK_RotateWindows:           0x1008FF74,
    XF86XK_RotationPB:              0x1008FF75,
    XF86XK_RotationKB:              0x1008FF76,
    XF86XK_Save:                    0x1008FF77,
    XF86XK_ScrollUp:                0x1008FF78,
    XF86XK_ScrollDown:              0x1008FF79,
    XF86XK_ScrollClick:             0x1008FF7A,
    XF86XK_Send:                    0x1008FF7B,
    XF86XK_Spell:                   0x1008FF7C,
    XF86XK_SplitScreen:             0x1008FF7D,
    XF86XK_Support:                 0x1008FF7E,
    XF86XK_TaskPane:                0x1008FF7F,
    XF86XK_Terminal:                0x1008FF80,
    XF86XK_Tools:                   0x1008FF81,
    XF86XK_Travel:                  0x1008FF82,
    XF86XK_UserPB:                  0x1008FF84,
    XF86XK_User1KB:                 0x1008FF85,
    XF86XK_User2KB:                 0x1008FF86,
    XF86XK_Video:                   0x1008FF87,
    XF86XK_WheelButton:             0x1008FF88,
    XF86XK_Word:                    0x1008FF89,
    XF86XK_Xfer:                    0x1008FF8A,
    XF86XK_ZoomIn:                  0x1008FF8B,
    XF86XK_ZoomOut:                 0x1008FF8C,
    XF86XK_Away:                    0x1008FF8D,
    XF86XK_Messenger:               0x1008FF8E,
    XF86XK_WebCam:                  0x1008FF8F,
    XF86XK_MailForward:             0x1008FF90,
    XF86XK_Pictures:                0x1008FF91,
    XF86XK_Music:                   0x1008FF92,
    XF86XK_Battery:                 0x1008FF93,
    XF86XK_Bluetooth:               0x1008FF94,
    XF86XK_WLAN:                    0x1008FF95,
    XF86XK_UWB:                     0x1008FF96,
    XF86XK_AudioForward:            0x1008FF97,
    XF86XK_AudioRepeat:             0x1008FF98,
    XF86XK_AudioRandomPlay:         0x1008FF99,
    XF86XK_Subtitle:                0x1008FF9A,
    XF86XK_AudioCycleTrack:         0x1008FF9B,
    XF86XK_CycleAngle:              0x1008FF9C,
    XF86XK_FrameBack:               0x1008FF9D,
    XF86XK_FrameForward:            0x1008FF9E,
    XF86XK_Time:                    0x1008FF9F,
    XF86XK_Select:                  0x1008FFA0,
    XF86XK_View:                    0x1008FFA1,
    XF86XK_TopMenu:                 0x1008FFA2,
    XF86XK_Red:                     0x1008FFA3,
    XF86XK_Green:                   0x1008FFA4,
    XF86XK_Yellow:                  0x1008FFA5,
    XF86XK_Blue:                    0x1008FFA6,
    XF86XK_Suspend:                 0x1008FFA7,
    XF86XK_Hibernate:               0x1008FFA8,
    XF86XK_TouchpadToggle:          0x1008FFA9,
    XF86XK_TouchpadOn:              0x1008FFB0,
    XF86XK_TouchpadOff:             0x1008FFB1,
    XF86XK_AudioMicMute:            0x1008FFB2,
    XF86XK_Switch_VT_1:             0x1008FE01,
    XF86XK_Switch_VT_2:             0x1008FE02,
    XF86XK_Switch_VT_3:             0x1008FE03,
    XF86XK_Switch_VT_4:             0x1008FE04,
    XF86XK_Switch_VT_5:             0x1008FE05,
    XF86XK_Switch_VT_6:             0x1008FE06,
    XF86XK_Switch_VT_7:             0x1008FE07,
    XF86XK_Switch_VT_8:             0x1008FE08,
    XF86XK_Switch_VT_9:             0x1008FE09,
    XF86XK_Switch_VT_10:            0x1008FE0A,
    XF86XK_Switch_VT_11:            0x1008FE0B,
    XF86XK_Switch_VT_12:            0x1008FE0C,
    XF86XK_Ungrab:                  0x1008FE20,
    XF86XK_ClearGrab:               0x1008FE21,
    XF86XK_Next_VMode:              0x1008FE22,
    XF86XK_Prev_VMode:              0x1008FE23,
    XF86XK_LogWindowTree:           0x1008FE24,
    XF86XK_LogGrabInfo:             0x1008FE25,
};

/** Unicode codepoints above Latin-1 that have a legacy keysym. */
const keysymsByCodepoint: Record<number, number> = {
    0x0100: 0x03c0, 0x0101: 0x03e0, 0x0102: 0x01c3, 0x0103: 0x01e3, 0x0104: 0x01a1, 0x0105: 0x01b1,
    0x0106: 0x01c6, 0x0107: 0x01e6, 0x0108: 0x02c6, 0x0109: 0x02e6, 0x010a: 0x02c5, 0x010b: 0x02e5,
    0x010c: 0x01c8, 0x010d: 0x01e8, 0x010e: 0x01cf, 0x010f: 0x01ef, 0x0110: 0x01d0, 0x0111: 0x01f0,
    0x0112: 0x03aa, 0x0113: 0x03ba, 0x0116: 0x03cc, 0x0117: 0x03ec, 0x0118: 0x01ca, 0x0119: 0x01ea,
    0x011a: 0x01cc, 0x011b: 0x01ec, 0x011c: 0x02d8, 0x011d: 0x02f8, 0x011e: 0x02ab, 0x011f: 0x02bb,
    0x0120: 0x02d5, 0x0121: 0x02f5, 0x0122: 0x03ab, 0x0123: 0x03bb, 0x0124: 0x02a6, 0x0125: 0x02b6,
    0x0126: 0x02a1, 0x0127: 0x02b1, 0x0128: 0x03a5, 0x0129: 0x03b5, 0x012a: 0x03cf, 0x012b: 0x03ef,
    0x012e: 0x03c7, 0x012f: 0x03e7, 0x0130: 0x02a9, 0x0131: 0x02b9, 0x0134: 0x02ac, 0x0135: 0x02bc,
    0x0136: 0x03d3, 0x0137: 0x03f3, 0x0138: 0x03a2, 0x0139: 0x01c5, 0x013a: 0x01e5, 0x013b: 0x03a6,
    0x013c: 0x03b6, 0x013d: 0x01a5, 0x013e: 0x01b5, 0x0141: 0x01a3, 0x0142: 0x01b3, 0x0143: 0x01d1,
    0x0144: 0x01f1, 0x0145: 0x03d1, 0x0146: 0x03f1, 0x0147: 0x01d2, 0x0148: 0x01f2, 0x014a: 0x03bd,
    0x014b: 0x03bf, 0x014c: 0x03d2, 0x014d: 0x03f2, 0x0150: 0x01d5, 0x0151: 0x01f5, 0x0152: 0x13bc,
    0x0153: 0x13bd, 0x0154: 0x01c0, 0x0155: 0x01e0, 0x0156: 0x03a3, 0x0157: 0x03b3, 0x0158: 0x01d8,
    0x0159: 0x01f8, 0x015a: 0x01a6, 0x015b: 0x01b6, 0x015c: 0x02de, 0x015d: 0x02fe, 0x015e: 0x01aa,
    0x015f: 0x01ba, 0x0160: 0x01a9, 0x0161: 0x01b9, 0x0162: 0x01de, 0x0163: 0x01fe, 0x0164: 0x01ab,
    0x0165: 0x01bb, 0x0166: 0x03ac, 0x0167: 0x03bc, 0x0168: 0x03dd, 0x0169: 0x03fd, 0x016a: 0x03de,
    0x016b: 0x03fe, 0x016c: 0x02dd, 0x016d: 0x02fd, 0x016e: 0x01d9, 0x016f: 0x01f9, 0x0170: 0x01db,
    0x0171: 0x01fb, 0x0172: 0x03d9, 0x0173: 0x03f9, 0x0178: 0x13be, 0x0179: 0x01ac, 0x017a: 0x01bc,
    0x017b: 0x01af, 0x017c: 0x01bf, 0x017d: 0x01ae, 0x017e: 0x01be, 0x0192: 0x08f6, 0x01d2: 0x10001d2,
    0x02c7: 0x01b7, 0x02d8: 0x01a2, 0x02d9: 0x01ff, 0x02db: 0x01b2, 0x02dd: 0x01bd, 0x0385: 0x07ae,
    0x0386: 0x07a1, 0x0388: 0x07a2, 0x0389: 0x07a3, 0x038a: 0x07a4, 0x038c: 0x07a7, 0x038e: 0x07a8,
    0x038f: 0x07ab, 0x0390: 0x07b6, 0x0391: 0x07c1, 0x0392: 0x07c2, 0x0393: 0x07c3, 0x0394: 0x07c4,
    0x0395: 0x07c5, 0x0396: 0x07c6, 0x0397: 0x07c7, 0x0398: 0x07c8, 0x0399: 0x07c9, 0x039a: 0x07ca,
    0x039b: 0x07cb, 0x039c: 0x07cc, 0x039d: 0x07cd, 0x039e: 0x07ce, 0x039f: 0x07cf, 0x03a0: 0x07d0,
    0x03a1: 0x07d1, 0x03a3: 0x07d2, 0x03a4: 0x07d4, 0x03a5: 0x07d5, 0x03a6: 0x07d6, 0x03a7: 0x07d7,
    0x03a8: 0x07d8, 0x03a9: 0x07d9, 0x03aa: 0x07a5, 0x03ab: 0x07a9, 0x03ac: 0x07b1, 0x03ad: 0x07b2,
    0x03ae: 0x07b3, 0x03af: 0x07b4, 0x03b0: 0x07ba, 0x03b1: 0x07e1, 0x03b2: 0x07e2, 0x03b3: 0x07e3,
    0x03b4: 0x07e4, 0x03b5: 0x07e5, 0x03b6: 0x07e6, 0x03b7: 0x07e7, 0x03b8: 0x07e8, 0x03b9: 0x07e9,
    0x03ba: 0x07ea, 0x03bb: 0x07eb, 0x03bc: 0x07ec, 0x03bd: 0x07ed, 0x03be: 0x07ee, 0x03bf: 0x07ef,
    0x03c0: 0x07f0, 0x03c1: 0x07f1, 0x03c2: 0x07f3, 0x03c3: 0x07f2, 0x03c4: 0x07f4, 0x03c5: 0x07f5,
    0x03c6: 0x07f6, 0x03c7: 0x07f7, 0x03c8: 0x07f8, 0x03c9: 0x07f9, 0x03ca: 0x07b5, 0x03cb: 0x07b9,
    0x03cc: 0x07b7, 0x03cd: 0x07b8, 0x03ce: 0x07bb, 0x0401: 0x06b3, 0x0402: 0x06b1, 0x0403: 0x06b2,
    0x0404: 0x06b4, 0x0405: 0x06b5, 0x0406: 0x06b6, 0x0407: 0x06b7, 0x0408: 0x06b8, 0x0409: 0x06b9,
    0x040a: 0x06ba, 0x040b: 0x06bb, 0x040c: 0x06bc, 0x040e: 0x06be, 0x040f: 0x06bf, 0x0410: 0x06e1,
    0x0411: 0x06e2, 0x0412: 0x06f7, 0x0413: 0x06e7, 0x0414: 0x06e4, 0x0415: 0x06e5, 0x0416: 0x06f6,
    0x0417: 0x06fa, 0x0418: 0x06e9, 0x0419: 0x06ea, 0x041a: 0x06eb, 0x041b: 0x06ec, 0x041c: 0x06ed,
    0x041d: 0x06ee, 0x041e: 0x06ef, 0x041f: 0x06f0, 0x0420: 0x06f2, 0x0421: 0x06f3, 0x0422: 0x06f4,
    0x0423: 0x06f5, 0x0424: 0x06e6, 0x0425: 0x06e8, 0x0426: 0x06e3, 0x0427: 0x06fe, 0x0428: 0x06fb,
    0x0429: 0x06fd, 0x042a: 0x06ff, 0x042b: 0x06f9, 0x042c: 0x06f8, 0x042d: 0x06fc, 0x042e: 0x06e0,
    0x042f: 0x06f1, 0x0430: 0x06c1, 0x0431: 0x06c2, 0x0432: 0x06d7, 0x0433: 0x06c7, 0x0434: 0x06c4,
    0x0435: 0x06c5, 0x0436: 0x06d6, 0x0437: 0x06da, 0x0438: 0x06c9, 0x0439: 0x06ca, 0x043a: 0x06cb,
    0x043b: 0x06cc, 0x043c: 0x06cd, 0x043d: 0x06ce, 0x043e: 0x06cf, 0x043f: 0x06d0, 0x0440: 0x06d2,
    0x0441: 0x06d3, 0x0442: 0x06d4, 0x0443: 0x06d5, 0x0444: 0x06c6, 0x0445: 0x06c8, 0x0446: 0x06c3,
    0x0447: 0x06de, 0x0448: 0x06db, 0x0449: 0x06dd, 0x044a: 0x06df, 0x044b: 0x06d9, 0x044c: 0x06d8,
    0x044d: 0x06dc, 0x044e: 0x06c0, 0x044f: 0x06d1, 0x0451: 0x06a3, 0x0452: 0x06a1, 0x0453: 0x06a2,
    0x0454: 0x06a4, 0x0455: 0x06a5, 0x0456: 0x06a6, 0x0457: 0x06a7, 0x0458: 0x06a8, 0x0459: 0x06a9,
    0x045a: 0x06aa, 0x045b: 0x06ab, 0x045c: 0x06ac, 0x045e: 0x06ae, 0x045f: 0x06af, 0x0490: 0x06bd,
    0x0491: 0x06ad, 0x05d0: 0x0ce0, 0x05d1: 0x0ce1, 0x05d2: 0x0ce2, 0x05d3: 0x0ce3, 0x05d4: 0x0ce4,
    0x05d5: 0x0ce5, 0x05d6: 0x0ce6, 0x05d7: 0x0ce7, 0x05d8: 0x0ce8, 0x05d9: 0x0ce9, 0x05da: 0x0cea,
    0x05db: 0x0ceb, 0x05dc: 0x0cec, 0x05dd: 0x0ced, 0x05de: 0x0cee, 0x05df: 0x0cef, 0x05e0: 0x0cf0,
    0x05e1: 0x0cf1, 0x05e2: 0x0cf2, 0x05e3: 0x0cf3, 0x05e4: 0x0cf4, 0x05e5: 0x0cf5, 0x05e6: 0x0cf6,
    0x05e7: 0x0cf7, 0x05e8: 0x0cf8, 0x05e9: 0x0cf9, 0x05ea: 0x0cfa, 0x060c: 0x05ac, 0x061b: 0x05bb,
    0x061f: 0x05bf, 0x0621: 0x05c1, 0x0622: 0x05c2, 0x0623: 0x05c3, 0x0624: 0x05c4, 0x0625: 0x05c5,
    0x0626: 0x05c6, 0x0627: 0x05c7, 0x0628: 0x05c8, 0x0629: 0x05c9, 0x062a: 0x05ca, 0x062b: 0x05cb,
    0x062c: 0x05cc, 0x062d: 0x05cd, 0x062e: 0x05ce, 0x062f: 0x05cf, 0x0630: 0x05d0, 0x0631: 0x05d1,
    0x0632: 0x05d2, 0x0633: 0x05d3, 0x0634: 0x05d4, 0x0635: 0x05d5, 0x0636: 0x05d6, 0x0637: 0x05d7,
    0x0638: 0x05d8, 0x0639: 0x05d9, 0x063a: 0x05da, 0x0640: 0x05e0, 0x0641: 0x05e1, 0x0642: 0x05e2,
    0x0643: 0x05e3, 0x0644: 0x05e4, 0x0645: 0x05e5, 0x0646: 0x05e6, 0x0647: 0x05e7, 0x0648: 0x05e8,
    0x0649: 0x05e9, 0x064a: 0x05ea, 0x064b: 0x05eb, 0x064c: 0x05ec, 0x064d: 0x05ed, 0x064e: 0x05ee,
    0x064f: 0x05ef, 0x0650: 0x05f0, 0x0651: 0x05f1, 0x0652: 0x05f2, 0x0e01: 0x0da1, 0x0e02: 0x0da2,
    0x0e03: 0x0da3, 0x0e04: 0x0da4, 0x0e05: 0x0da5, 0x0e06: 0x0da6, 0x0e07: 0x0da7, 0x0e08: 0x0da8,
    0x0e09: 0x0da9, 0x0e0a: 0x0daa, 0x0e0b: 0x0dab, 0x0e0c: 0x0dac, 0x0e0d: 0x0dad, 0x0e0e: 0x0dae,
    0x0e0f: 0x0daf, 0x0e10: 0x0db0, 0x0e11: 0x0db1, 0x0e12: 0x0db2, 0x0e13: 0x0db3, 0x0e14: 0x0db4,
    0x0e15: 0x0db5, 0x0e16: 0x0db6, 0x0e17: 0x0db7, 0x0e18: 0x0db8, 0x0e19: 0x0db9, 0x0e1a: 0x0dba,
    0x0e1b: 0x0dbb, 0x0e1c: 0x0dbc, 0x0e1d: 0x0dbd, 0x0e1e: 0x0dbe, 0x0e1f: 0x0dbf, 0x0e20: 0x0dc0,
    0x0e21: 0x0dc1, 0x0e22: 0x0dc2, 0x0e23: 0x0dc3, 0x0e24: 0x0dc4, 0x0e25: 0x0dc5, 0x0e26: 0x0dc6,
    0x0e27: 0x0dc7, 0x0e28: 0x0dc8, 0x0e29: 0x0dc9, 0x0e2a: 0x0dca, 0x0e2b: 0x0dcb, 0x0e2c: 0x0dcc,
    0x0e2d: 0x0dcd, 0x0e2e: 0x0dce, 0x0e2f: 0x0dcf, 0x0e30: 0x0dd0, 0x0e31: 0x0dd1, 0x0e32: 0x0dd2,
    0x0e33: 0x0dd3, 0x0e34: 0x0dd4, 0x0e35: 0x0dd5, 0x0e36: 0x0dd6, 0x0e37: 0x0dd7, 0x0e38: 0x0dd8,
    0x0e39: 0x0dd9, 0x0e3a: 0x0dda, 0x0e3f: 0x0ddf, 0x0e40: 0x0de0, 0x0e41: 0x0de1, 0x0e42: 0x0de2,
    0x0e43: 0x0de3, 0x0e44: 0x0de4, 0x0e45: 0x0de5, 0x0e46: 0x0de6, 0x0e47: 0x0de7, 0x0e48: 0x0de8,
    0x0e49: 0x0de9, 0x0e4a: 0x0dea, 0x0e4b: 0x0deb, 0x0e4c: 0x0dec, 0x0e4d: 0x0ded, 0x0e50: 0x0df0,
    0x0e51: 0x0df1, 0x0e52: 0x0df2, 0x0e53: 0x0df3, 0x0e54: 0x0df4, 0x0e55: 0x0df5, 0x0e56: 0x0df6,
    0x0e57: 0x0df7, 0x0e58: 0x0df8, 0x0e59: 0x0df9, 0x2002: 0x0aa2, 0x2003: 0x0aa1, 0x2004: 0x0aa3,
    0x2005: 0x0aa4, 0x2007: 0x0aa5, 0x2008: 0x0aa6, 0x2009: 0x0aa7, 0x200a: 0x0aa8, 0x2012: 0x0abb,
    0x2013: 0x0aaa, 0x2014: 0x0aa9, 0x2015: 0x07af, 0x2017: 0x0cdf, 0x2018: 0x0ad0, 0x2019: 0x0ad1,
    0x201a: 0x0afd, 0x201c: 0x0ad2, 0x201d: 0x0ad3, 0x201e: 0x0afe, 0x2020: 0x0af1, 0x2021: 0x0af2,
    0x2022: 0x0ae6, 0x2025: 0x0aaf, 0x2026: 0x0aae, 0x2030: 0x0ad5, 0x2032: 0x0ad6, 0x2033: 0x0ad7,
    0x2038: 0x0afc, 0x203e: 0x047e, 0x20a9: 0x0eff, 0x20ac: 0x20ac, 0x2105: 0x0ab8, 0x2116: 0x06b0,
    0x2117: 0x0afb, 0x211e: 0x0ad4, 0x2122: 0x0ac9, 0x2153: 0x0ab0, 0x2154: 0x0ab1, 0x2155: 0x0ab2,
    0x2156: 0x0ab3, 0x2157: 0x0ab4, 0x2158: 0x0ab5, 0x2159: 0x0ab6, 0x215a: 0x0ab7, 0x215b: 0x0ac3,
    0x215c: 0x0ac4, 0x215d: 0x0ac5, 0x215e: 0x0ac6, 0x2190: 0x08fb, 0x2191: 0x08fc, 0x2192: 0x08fd,
    0x2193: 0x08fe, 0x21d2: 0x08ce, 0x21d4: 0x08cd, 0x2202: 0x08ef, 0x2207: 0x08c5, 0x2218: 0x0bca,
    0x221a: 0x08d6, 0x221d: 0x08c1, 0x221e: 0x08c2, 0x2227: 0x08de, 0x2228: 0x08df, 0x2229: 0x08dc,
    0x222a: 0x08dd, 0x222b: 0x08bf, 0x2234: 0x08c0, 0x223c: 0x08c8, 0x2243: 0x08c9, 0x2245: 0x1002245,
    0x2260: 0x08bd, 0x2261: 0x08cf, 0x2264: 0x08bc, 0x2265: 0x08be, 0x2282: 0x08da, 0x2283: 0x08db,
    0x22a2: 0x0bfc, 0x22a3: 0x0bdc, 0x22a4: 0x0bc2, 0x22a5: 0x0bce, 0x2308: 0x0bd3, 0x230a: 0x0bc4,
    0x2315: 0x0afa, 0x2320: 0x08a4, 0x2321: 0x08a5, 0x2395: 0x0bcc, 0x239b: 0x08ab, 0x239d: 0x08ac,
    0x239e: 0x08ad, 0x23a0: 0x08ae, 0x23a1: 0x08a7, 0x23a3: 0x08a8, 0x23a4: 0x08a9, 0x23a6: 0x08aa,
    0x23a8: 0x08af, 0x23ac: 0x08b0, 0x23b7: 0x08a1, 0x23ba: 0x09ef, 0x23bb: 0x09f0, 0x23bc: 0x09f2,
    0x23bd: 0x09f3, 0x2409: 0x09e2, 0x240a: 0x09e5, 0x240b: 0x09e9, 0x240c: 0x09e3, 0x240d: 0x09e4,
    0x2423: 0x0aac, 0x2424: 0x09e8, 0x2500: 0x08a3, 0x2502: 0x08a6, 0x250c: 0x08a2, 0x2510: 0x09eb,
    0x2514: 0x09ed, 0x2518: 0x09ea, 0x251c: 0x09f4, 0x2524: 0x09f5, 0x252c: 0x09f7, 0x2534: 0x09f6,
    0x253c: 0x09ee, 0x2592: 0x09e1, 0x25aa: 0x0ae7, 0x25ab: 0x0ae1, 0x25ac: 0x0adb, 0x25ad: 0x0ae2,
    0x25ae: 0x0adf, 0x25af: 0x0acf, 0x25b2: 0x0ae8, 0x25b3: 0x0ae3, 0x25b6: 0x0add, 0x25b7: 0x0acd,
    0x25bc: 0x0ae9, 0x25bd: 0x0ae4, 0x25c0: 0x0adc, 0x25c1: 0x0acc, 0x25c6: 0x09e0, 0x25cb: 0x0ace,
    0x25cf: 0x0ade, 0x25e6: 0x0ae0, 0x2606: 0x0ae5, 0x260e: 0x0af9, 0x2613: 0x0aca, 0x261c: 0x0aea,
    0x261e: 0x0aeb, 0x2640: 0x0af8, 0x2642: 0x0af7, 0x2663: 0x0aec, 0x2665: 0x0aee, 0x2666: 0x0aed,
    0x266d: 0x0af6, 0x266f: 0x0af5, 0x2713: 0x0af3, 0x2717: 0x0af4, 0x271d: 0x0ad9, 0x2720: 0x0af0,
    0x27e8: 0x0abc, 0x27e9: 0x0abe, 0x3001: 0x04a4, 0x3002: 0x04a1, 0x300c: 0x04a2, 0x300d: 0x04a3,
    0x309b: 0x04de, 0x309c: 0x04df, 0x30a1: 0x04a7, 0x30a2: 0x04b1, 0x30a3: 0x04a8, 0x30a4: 0x04b2,
    0x30a5: 0x04a9, 0x30a6: 0x04b3, 0x30a7: 0x04aa, 0x30a8: 0x04b4, 0x030a9: 0x04ab, 0x30aa: 0x04b5,
    0x30ab: 0x04b6, 0x30ad: 0x04b7, 0x30af: 0x04b8, 0x30b1: 0x04b9, 0x30b3: 0x04ba, 0x30b5: 0x04bb,
    0x30b7: 0x04bc, 0x30b9: 0x04bd, 0x30bb: 0x04be, 0x30bd: 0x04bf, 0x30bf: 0x04c0, 0x30c1: 0x04c1,
    0x30c3: 0x04af, 0x30c4: 0x04c2, 0x30c6: 0x04c3, 0x30c8: 0x04c4, 0x30ca: 0x04c5, 0x30cb: 0x04c6,
    0x30cc: 0x04c7, 0x30cd: 0x04c8, 0x30ce: 0x04c9, 0x30cf: 0x04ca, 0x30d2: 0x04cb, 0x30d5: 0x04cc,
    0x30d8: 0x04cd, 0x30db: 0x04ce, 0x30de: 0x04cf, 0x30df: 0x04d0, 0x30e0: 0x04d1, 0x30e1: 0x04d2,
    0x30e2: 0x04d3, 0x30e3: 0x04ac, 0x30e4: 0x04d4, 0x30e5: 0x04ad, 0x30e6: 0x04d5, 0x30e7: 0x04ae,
    0x30e8: 0x04d6, 0x30e9: 0x04d7, 0x30ea: 0x04d8, 0x30eb: 0x04d9, 0x30ec: 0x04da, 0x30ed: 0x04db,
    0x30ef: 0x04dc, 0x30f2: 0x04a6, 0x30f3: 0x04dd, 0x30fb: 0x04a5, 0x30fc: 0x04b0,
};
/** Keysym for a codepoint: Latin-1 directly, the legacy table, else the Unicode keysym range. */
const Keysyms = {
    lookup: function(u: number): number {
        if ((u >= 0x20) && (u <= 0xff)) { return u; }
        const keysym = keysymsByCodepoint[u];
        if (keysym !== undefined) { return keysym; }
        return 0x01000000 | u;
    }
};

/** `event.key` name to keysyms indexed by DOM key location (standard, left, right, numpad). */
const DOMKeyTable: Record<string, number[]> = {};
(function(): void {
    function addStandard(key: string, standard: number): void {
        if (standard === undefined) throw new Error("Undefined keysym for key \"" + key + "\"");
        if (key in DOMKeyTable) throw new Error("Duplicate entry for key \"" + key + "\"");
        DOMKeyTable[key] = [standard, standard, standard, standard];
    }
    function addLeftRight(key: string, left: number, right: number): void {
        if (left === undefined) throw new Error("Undefined keysym for key \"" + key + "\"");
        if (right === undefined) throw new Error("Undefined keysym for key \"" + key + "\"");
        if (key in DOMKeyTable) throw new Error("Duplicate entry for key \"" + key + "\"");
        DOMKeyTable[key] = [left, left, right, left];
    }
    function addNumpad(key: string, standard: number, numpad: number): void {
        if (standard === undefined) throw new Error("Undefined keysym for key \"" + key + "\"");
        if (numpad === undefined) throw new Error("Undefined keysym for key \"" + key + "\"");
        if (key in DOMKeyTable) throw new Error("Duplicate entry for key \"" + key + "\"");
        DOMKeyTable[key] = [standard, standard, standard, numpad];
    }
    addLeftRight("Alt", KeyTable.XK_Alt_L, KeyTable.XK_Alt_R);
    addStandard("AltGraph", KeyTable.XK_ISO_Level3_Shift);
    addStandard("CapsLock", KeyTable.XK_Caps_Lock);
    addLeftRight("Control", KeyTable.XK_Control_L, KeyTable.XK_Control_R);
    addLeftRight("Meta", KeyTable.XK_Super_L, KeyTable.XK_Super_R);
    addStandard("NumLock", KeyTable.XK_Num_Lock);
    addStandard("ScrollLock", KeyTable.XK_Scroll_Lock);
    addLeftRight("Shift", KeyTable.XK_Shift_L, KeyTable.XK_Shift_R);
    addNumpad("Enter", KeyTable.XK_Return, KeyTable.XK_KP_Enter);
    addStandard("Tab", KeyTable.XK_Tab);
    addNumpad(" ", KeyTable.XK_space, KeyTable.XK_KP_Space);
    addNumpad("ArrowDown", KeyTable.XK_Down, KeyTable.XK_KP_Down);
    addNumpad("ArrowLeft", KeyTable.XK_Left, KeyTable.XK_KP_Left);
    addNumpad("ArrowRight", KeyTable.XK_Right, KeyTable.XK_KP_Right);
    addNumpad("ArrowUp", KeyTable.XK_Up, KeyTable.XK_KP_Up);
    addNumpad("End", KeyTable.XK_End, KeyTable.XK_KP_End);
    addNumpad("Home", KeyTable.XK_Home, KeyTable.XK_KP_Home);
    addNumpad("PageDown", KeyTable.XK_Next, KeyTable.XK_KP_Next);
    addNumpad("PageUp", KeyTable.XK_Prior, KeyTable.XK_KP_Prior);
    addStandard("Backspace", KeyTable.XK_BackSpace);
    addNumpad("Clear", KeyTable.XK_Clear, KeyTable.XK_KP_Begin);
    addStandard("Copy", KeyTable.XF86XK_Copy);
    addStandard("Cut", KeyTable.XF86XK_Cut);
    addNumpad("Delete", KeyTable.XK_Delete, KeyTable.XK_KP_Delete);
    addNumpad("Insert", KeyTable.XK_Insert, KeyTable.XK_KP_Insert);
    addStandard("Paste", KeyTable.XF86XK_Paste);
    addStandard("Redo", KeyTable.XK_Redo);
    addStandard("Undo", KeyTable.XK_Undo);
    addStandard("Cancel", KeyTable.XK_Cancel);
    addStandard("ContextMenu", KeyTable.XK_Menu);
    addStandard("Escape", KeyTable.XK_Escape);
    addStandard("Execute", KeyTable.XK_Execute);
    addStandard("Find", KeyTable.XK_Find);
    addStandard("Help", KeyTable.XK_Help);
    addStandard("Pause", KeyTable.XK_Pause);
    addStandard("Select", KeyTable.XK_Select);
    addStandard("ZoomIn", KeyTable.XF86XK_ZoomIn);
    addStandard("ZoomOut", KeyTable.XF86XK_ZoomOut);
    addStandard("BrightnessDown", KeyTable.XF86XK_MonBrightnessDown);
    addStandard("BrightnessUp", KeyTable.XF86XK_MonBrightnessUp);
    addStandard("Eject", KeyTable.XF86XK_Eject);
    addStandard("LogOff", KeyTable.XF86XK_LogOff);
    addStandard("Power", KeyTable.XF86XK_PowerOff);
    addStandard("PowerOff", KeyTable.XF86XK_PowerDown);
    addStandard("PrintScreen", KeyTable.XK_Print);
    addStandard("Hibernate", KeyTable.XF86XK_Hibernate);
    addStandard("Standby", KeyTable.XF86XK_Standby);
    addStandard("WakeUp", KeyTable.XF86XK_WakeUp);
    addStandard("AllCandidates", KeyTable.XK_MultipleCandidate);
    addStandard("Alphanumeric", KeyTable.XK_Eisu_toggle);
    addStandard("CodeInput", KeyTable.XK_Codeinput);
    addStandard("Compose", KeyTable.XK_Multi_key);
    addStandard("Convert", KeyTable.XK_Henkan);
    addStandard("GroupFirst", KeyTable.XK_ISO_First_Group);
    addStandard("GroupLast", KeyTable.XK_ISO_Last_Group);
    addStandard("GroupNext", KeyTable.XK_ISO_Next_Group);
    addStandard("GroupPrevious", KeyTable.XK_ISO_Prev_Group);
    addStandard("NonConvert", KeyTable.XK_Muhenkan);
    addStandard("PreviousCandidate", KeyTable.XK_PreviousCandidate);
    addStandard("SingleCandidate", KeyTable.XK_SingleCandidate);
    addStandard("HangulMode", KeyTable.XK_Hangul);
    addStandard("HanjaMode", KeyTable.XK_Hangul_Hanja);
    addStandard("JunjaMode", KeyTable.XK_Hangul_Jeonja);
    addStandard("Eisu", KeyTable.XK_Eisu_toggle);
    addStandard("Hankaku", KeyTable.XK_Hankaku);
    addStandard("Hiragana", KeyTable.XK_Hiragana);
    addStandard("HiraganaKatakana", KeyTable.XK_Hiragana_Katakana);
    addStandard("KanaMode", KeyTable.XK_Kana_Shift);
    addStandard("KanjiMode", KeyTable.XK_Kanji);
    addStandard("Katakana", KeyTable.XK_Katakana);
    addStandard("Romaji", KeyTable.XK_Romaji);
    addStandard("Zenkaku", KeyTable.XK_Zenkaku);
    addStandard("ZenkakuHankaku", KeyTable.XK_Zenkaku_Hankaku);
    addStandard("F1", KeyTable.XK_F1); addStandard("F2", KeyTable.XK_F2); addStandard("F3", KeyTable.XK_F3);
    addStandard("F4", KeyTable.XK_F4); addStandard("F5", KeyTable.XK_F5); addStandard("F6", KeyTable.XK_F6);
    addStandard("F7", KeyTable.XK_F7); addStandard("F8", KeyTable.XK_F8); addStandard("F9", KeyTable.XK_F9);
    addStandard("F10", KeyTable.XK_F10); addStandard("F11", KeyTable.XK_F11); addStandard("F12", KeyTable.XK_F12);
    addStandard("F13", KeyTable.XK_F13); addStandard("F14", KeyTable.XK_F14); addStandard("F15", KeyTable.XK_F15);
    addStandard("F16", KeyTable.XK_F16); addStandard("F17", KeyTable.XK_F17); addStandard("F18", KeyTable.XK_F18);
    addStandard("F19", KeyTable.XK_F19); addStandard("F20", KeyTable.XK_F20); addStandard("F21", KeyTable.XK_F21);
    addStandard("F22", KeyTable.XK_F22); addStandard("F23", KeyTable.XK_F23); addStandard("F24", KeyTable.XK_F24);
    addStandard("F25", KeyTable.XK_F25); addStandard("F26", KeyTable.XK_F26); addStandard("F27", KeyTable.XK_F27);
    addStandard("F28", KeyTable.XK_F28); addStandard("F29", KeyTable.XK_F29); addStandard("F30", KeyTable.XK_F30);
    addStandard("F31", KeyTable.XK_F31); addStandard("F32", KeyTable.XK_F32); addStandard("F33", KeyTable.XK_F33);
    addStandard("F34", KeyTable.XK_F34); addStandard("F35", KeyTable.XK_F35);
    addStandard("Close", KeyTable.XF86XK_Close);
    addStandard("MailForward", KeyTable.XF86XK_MailForward);
    addStandard("MailReply", KeyTable.XF86XK_Reply);
    addStandard("MailSend", KeyTable.XF86XK_Send);
    addStandard("MediaFastForward", KeyTable.XF86XK_AudioForward);
    addStandard("MediaPause", KeyTable.XF86XK_AudioPause);
    addStandard("MediaPlay", KeyTable.XF86XK_AudioPlay);
    // The toggle keyboards have; X names no keysym for it and sends XF86AudioPlay.
    addStandard("MediaPlayPause", KeyTable.XF86XK_AudioPlay);
    addStandard("MediaRecord", KeyTable.XF86XK_AudioRecord);
    addStandard("MediaRewind", KeyTable.XF86XK_AudioRewind);
    addStandard("MediaStop", KeyTable.XF86XK_AudioStop);
    addStandard("MediaTrackNext", KeyTable.XF86XK_AudioNext);
    addStandard("MediaTrackPrevious", KeyTable.XF86XK_AudioPrev);
    addStandard("New", KeyTable.XF86XK_New);
    addStandard("Open", KeyTable.XF86XK_Open);
    addStandard("Print", KeyTable.XK_Print);
    addStandard("Save", KeyTable.XF86XK_Save);
    addStandard("SpellCheck", KeyTable.XF86XK_Spell);
    addStandard("AudioVolumeDown", KeyTable.XF86XK_AudioLowerVolume);
    addStandard("AudioVolumeUp", KeyTable.XF86XK_AudioRaiseVolume);
    addStandard("AudioVolumeMute", KeyTable.XF86XK_AudioMute);
    addStandard("MicrophoneVolumeMute", KeyTable.XF86XK_AudioMicMute);
    addStandard("LaunchApplication1", KeyTable.XF86XK_MyComputer);
    addStandard("LaunchApplication2", KeyTable.XF86XK_Calculator);
    addStandard("LaunchCalendar", KeyTable.XF86XK_Calendar);
    addStandard("LaunchMail", KeyTable.XF86XK_Mail);
    addStandard("LaunchMediaPlayer", KeyTable.XF86XK_AudioMedia);
    addStandard("LaunchMusicPlayer", KeyTable.XF86XK_Music);
    addStandard("LaunchPhone", KeyTable.XF86XK_Phone);
    addStandard("LaunchScreenSaver", KeyTable.XF86XK_ScreenSaver);
    addStandard("LaunchSpreadsheet", KeyTable.XF86XK_Excel);
    addStandard("LaunchWebBrowser", KeyTable.XF86XK_WWW);
    addStandard("LaunchWebCam", KeyTable.XF86XK_WebCam);
    addStandard("LaunchWordProcessor", KeyTable.XF86XK_Word);
    addStandard("BrowserBack", KeyTable.XF86XK_Back);
    addStandard("BrowserFavorites", KeyTable.XF86XK_Favorites);
    addStandard("BrowserForward", KeyTable.XF86XK_Forward);
    addStandard("BrowserHome", KeyTable.XF86XK_HomePage);
    addStandard("BrowserRefresh", KeyTable.XF86XK_Refresh);
    addStandard("BrowserSearch", KeyTable.XF86XK_Search);
    addStandard("BrowserStop", KeyTable.XF86XK_Stop);
    addStandard("Dimmer", KeyTable.XF86XK_BrightnessAdjust);
    addStandard("MediaAudioTrack", KeyTable.XF86XK_AudioCycleTrack);
    addStandard("RandomToggle", KeyTable.XF86XK_AudioRandomPlay);
    addStandard("SplitScreenToggle", KeyTable.XF86XK_SplitScreen);
    addStandard("Subtitle", KeyTable.XF86XK_Subtitle);
    addStandard("VideoModeNext", KeyTable.XF86XK_Next_VMode);
    addNumpad("=", KeyTable.XK_equal, KeyTable.XK_KP_Equal);
    addNumpad("+", KeyTable.XK_plus, KeyTable.XK_KP_Add);
    addNumpad("-", KeyTable.XK_minus, KeyTable.XK_KP_Subtract);
    addNumpad("*", KeyTable.XK_asterisk, KeyTable.XK_KP_Multiply);
    addNumpad("/", KeyTable.XK_slash, KeyTable.XK_KP_Divide);
    addNumpad(".", KeyTable.XK_period, KeyTable.XK_KP_Decimal);
    addNumpad(",", KeyTable.XK_comma, KeyTable.XK_KP_Separator);
    addNumpad("0", KeyTable.XK_0, KeyTable.XK_KP_0);
    addNumpad("1", KeyTable.XK_1, KeyTable.XK_KP_1);
    addNumpad("2", KeyTable.XK_2, KeyTable.XK_KP_2);
    addNumpad("3", KeyTable.XK_3, KeyTable.XK_KP_3);
    addNumpad("4", KeyTable.XK_4, KeyTable.XK_KP_4);
    addNumpad("5", KeyTable.XK_5, KeyTable.XK_KP_5);
    addNumpad("6", KeyTable.XK_6, KeyTable.XK_KP_6);
    addNumpad("7", KeyTable.XK_7, KeyTable.XK_KP_7);
    addNumpad("8", KeyTable.XK_8, KeyTable.XK_KP_8);
    addNumpad("9", KeyTable.XK_9, KeyTable.XK_KP_9);
})();

/** Legacy `keyCode` to `event.code`, for engines without `code`. */
const vkeys: Record<number, string> = {
    0x08: 'Backspace', 0x09: 'Tab', 0x0a: 'NumpadClear', 0x0d: 'Enter',
    0x10: 'ShiftLeft', 0x11: 'ControlLeft', 0x12: 'AltLeft', 0x13: 'Pause',
    0x14: 'CapsLock', 0x15: 'Lang1', 0x19: 'Lang2', 0x1b: 'Escape',
    0x1c: 'Convert', 0x1d: 'NonConvert', 0x20: 'Space', 0x21: 'PageUp',
    0x22: 'PageDown', 0x23: 'End', 0x24: 'Home', 0x25: 'ArrowLeft',
    0x26: 'ArrowUp', 0x27: 'ArrowRight', 0x28: 'ArrowDown', 0x29: 'Select',
    0x2c: 'PrintScreen', 0x2d: 'Insert', 0x2e: 'Delete', 0x2f: 'Help',
    0x30: 'Digit0', 0x31: 'Digit1', 0x32: 'Digit2', 0x33: 'Digit3',
    0x34: 'Digit4', 0x35: 'Digit5', 0x36: 'Digit6', 0x37: 'Digit7',
    0x38: 'Digit8', 0x39: 'Digit9', 0x5b: 'MetaLeft', 0x5c: 'MetaRight',
    0x5d: 'ContextMenu', 0x5f: 'Sleep', 0x60: 'Numpad0', 0x61: 'Numpad1',
    0x62: 'Numpad2', 0x63: 'Numpad3', 0x64: 'Numpad4', 0x65: 'Numpad5',
    0x66: 'Numpad6', 0x67: 'Numpad7', 0x68: 'Numpad8', 0x69: 'Numpad9',
    0x6a: 'NumpadMultiply', 0x6b: 'NumpadAdd', 0x6c: 'NumpadDecimal',
    0x6d: 'NumpadSubtract', 0x6e: 'NumpadDecimal', 0x6f: 'NumpadDivide',
    0x70: 'F1', 0x71: 'F2', 0x72: 'F3', 0x73: 'F4', 0x74: 'F5', 0x75: 'F6',
    0x76: 'F7', 0x77: 'F8', 0x78: 'F9', 0x79: 'F10', 0x7a: 'F11', 0x7b: 'F12',
    0x7c: 'F13', 0x7d: 'F14', 0x7e: 'F15', 0x7f: 'F16', 0x80: 'F17', 0x81: 'F18',
    0x82: 'F19', 0x83: 'F20', 0x84: 'F21', 0x85: 'F22', 0x86: 'F23', 0x87: 'F24',
    0x90: 'NumLock', 0x91: 'ScrollLock', 0xa6: 'BrowserBack', 0xa7: 'BrowserForward',
    0xa8: 'BrowserRefresh', 0xa9: 'BrowserStop', 0xaa: 'BrowserSearch',
    0xab: 'BrowserFavorites', 0xac: 'BrowserHome', 0xad: 'AudioVolumeMute',
    0xae: 'AudioVolumeDown', 0xaf: 'AudioVolumeUp', 0xb0: 'MediaTrackNext',
    0xb1: 'MediaTrackPrevious', 0xb2: 'MediaStop', 0xb3: 'MediaPlayPause',
    0xb4: 'LaunchMail', 0xb5: 'MediaSelect', 0xb6: 'LaunchApp1',
    0xb7: 'LaunchApp2', 0xe1: 'AltRight',
};

/** `event.code` to `event.key` for keys whose name is fixed, for engines without `key`. */
const fixedkeys: Record<string, string> = {
    'Backspace': 'Backspace', 'AltLeft': 'Alt', 'AltRight': 'Alt',
    'CapsLock': 'CapsLock', 'ContextMenu': 'ContextMenu', 'ControlLeft': 'Control',
    'ControlRight': 'Control', 'Enter': 'Enter', 'MetaLeft': 'Meta',
    'MetaRight': 'Meta', 'ShiftLeft': 'Shift', 'ShiftRight': 'Shift',
    'Tab': 'Tab', 'Delete': 'Delete', 'End': 'End', 'Help': 'Help',
    'Home': 'Home', 'Insert': 'Insert', 'PageDown': 'PageDown', 'PageUp': 'PageUp',
    'ArrowDown': 'ArrowDown', 'ArrowLeft': 'ArrowLeft', 'ArrowRight': 'ArrowRight',
    'ArrowUp': 'ArrowUp', 'NumLock': 'NumLock', 'NumpadBackspace': 'Backspace',
    'NumpadClear': 'Clear', 'Escape': 'Escape',
    'F1': 'F1', 'F2': 'F2', 'F3': 'F3', 'F4': 'F4', 'F5': 'F5', 'F6': 'F6',
    'F7': 'F7', 'F8': 'F8', 'F9': 'F9', 'F10': 'F10', 'F11': 'F11', 'F12': 'F12',
    'F13': 'F13', 'F14': 'F14', 'F15': 'F15', 'F16': 'F16', 'F17': 'F17', 'F18': 'F18',
    'F19': 'F19', 'F20': 'F20', 'F21': 'F21', 'F22': 'F22', 'F23': 'F23', 'F24': 'F24',
    'F25': 'F25', 'F26': 'F26', 'F27': 'F27', 'F28': 'F28', 'F29': 'F29', 'F30': 'F30',
    'F31': 'F31', 'F32': 'F32', 'F33': 'F33', 'F34': 'F34', 'F35': 'F35',
    'PrintScreen': 'PrintScreen', 'ScrollLock': 'ScrollLock', 'Pause': 'Pause',
    'BrowserBack': 'BrowserBack', 'BrowserFavorites': 'BrowserFavorites',
    'BrowserForward': 'BrowserForward', 'BrowserHome': 'BrowserHome',
    'BrowserRefresh': 'BrowserRefresh', 'BrowserSearch': 'BrowserSearch',
    'BrowserStop': 'BrowserStop', 'Eject': 'Eject', 'LaunchApp1': 'LaunchMyComputer',
    'LaunchApp2': 'LaunchCalendar', 'LaunchMail': 'LaunchMail',
    'MediaPlayPause': 'MediaPlay', 'MediaStop': 'MediaStop',
    'MediaTrackNext': 'MediaTrackNext', 'MediaTrackPrevious': 'MediaTrackPrevious',
    'Power': 'Power', 'Sleep': 'Sleep', 'AudioVolumeDown': 'AudioVolumeDown',
    'AudioVolumeMute': 'AudioVolumeMute', 'AudioVolumeUp': 'AudioVolumeUp',
    'WakeUp': 'WakeUp',
};

/** Platform and engine probes that select keyboard quirks. */
const browser = {
    isMac: isApplePlatform,
    isIOS: function(): boolean { return /iPod|iPhone|iPad/.test(navigator.platform); },
    isWindows: function(): boolean { return /Win/.test(navigator.platform); },
    isLinux: function(): boolean { return /Linux/.test(navigator.platform); },
    /** macOS proper, a narrower question than `isMac` (util.ts). */
    isMacDesktop,
    /**
     * Whether the engine delivers an IME commit on the textInput event; where
     * it does not exist, compositionend is the only carrier of the committed
     * text.
     */
    hasTextInput: function(): boolean { return typeof window.TextEvent === 'function'; },
    isChrome: function(): boolean {
        const brands = (navigator.userAgentData && navigator.userAgentData.brands) || [];
        if (brands.some((b: { brand: string; version: string; }): boolean => /Chromium|Google Chrome/.test(b.brand))) return true;
        return !!window.chrome && (!!window.chrome.webstore || !!window.chrome.runtime);
    },
    isSafari: function(): boolean { return /Safari/.test(navigator.userAgent) && !/Chrome/.test(navigator.userAgent); },
    isFirefox: function(): boolean { return /Firefox\//.test(navigator.userAgent); },
};

/** Codes of the modifiers no layout picks a character with, so a chord holding
 *  one names a shortcut. Codes rather than keysyms, since the platform remaps
 *  move those around: macOS Command is sent as Alt_L. */
const SHORTCUT_MODIFIER_CODES = ['ControlLeft', 'ControlRight', 'MetaLeft', 'MetaRight'];

/**
 * Whether a keysym is a chord modifier: one that turns the key sent under it
 * into a shortcut rather than a character.
 * @param keysym
 * @returns
 */
function _isChordModifierKeysym(keysym: number): boolean {
    return keysym === KeyTable.XK_Control_L || keysym === KeyTable.XK_Control_R ||
        keysym === KeyTable.XK_Alt_L || keysym === KeyTable.XK_Alt_R ||
        keysym === KeyTable.XK_Super_L || keysym === KeyTable.XK_Super_R ||
        keysym === KeyTable.XK_Meta_L || keysym === KeyTable.XK_Meta_R;
}

/** Keysym to `getModifierState()` name, for a code whose own name is wrong: an
 *  xkb swap leaves an Alt code holding Control_L, and the macOS remaps leave a
 *  Meta code holding Alt_L and an Alt code holding Mode_switch or Meta_L. */
const MODIFIER_STATE_BY_KEYSYM = {
    [KeyTable.XK_Shift_L]: 'Shift', [KeyTable.XK_Shift_R]: 'Shift',
    [KeyTable.XK_Control_L]: 'Control', [KeyTable.XK_Control_R]: 'Control',
    [KeyTable.XK_Alt_L]: 'Alt', [KeyTable.XK_Alt_R]: 'Alt',
    [KeyTable.XK_Meta_L]: 'Meta', [KeyTable.XK_Meta_R]: 'Meta',
    [KeyTable.XK_Super_L]: 'Meta', [KeyTable.XK_Super_R]: 'Meta',
    [KeyTable.XK_ISO_Level3_Shift]: 'Alt', [KeyTable.XK_Mode_switch]: 'Alt',
};

/** Keypad keysyms sent as their main-keyboard equivalents, the NumLock-on set. */
const NumpadTranslations_NumLockOn = {
    [KeyTable.XK_KP_Space]: KeyTable.XK_space,
    [KeyTable.XK_KP_Enter]: KeyTable.XK_Return,
    [KeyTable.XK_KP_Equal]: KeyTable.XK_equal,
    [KeyTable.XK_KP_Multiply]: KeyTable.XK_asterisk,
    [KeyTable.XK_KP_Add]: KeyTable.XK_plus,
    [KeyTable.XK_KP_Separator]: KeyTable.XK_comma,
    [KeyTable.XK_KP_Subtract]: KeyTable.XK_minus,
    [KeyTable.XK_KP_Decimal]: KeyTable.XK_period,
    [KeyTable.XK_KP_Divide]: KeyTable.XK_slash,
    [KeyTable.XK_KP_0]: KeyTable.XK_0,
    [KeyTable.XK_KP_1]: KeyTable.XK_1,
    [KeyTable.XK_KP_2]: KeyTable.XK_2,
    [KeyTable.XK_KP_3]: KeyTable.XK_3,
    [KeyTable.XK_KP_4]: KeyTable.XK_4,
    [KeyTable.XK_KP_5]: KeyTable.XK_5,
    [KeyTable.XK_KP_6]: KeyTable.XK_6,
    [KeyTable.XK_KP_7]: KeyTable.XK_7,
    [KeyTable.XK_KP_8]: KeyTable.XK_8,
    [KeyTable.XK_KP_9]: KeyTable.XK_9,
};

/** Keypad keysyms sent as their main-keyboard equivalents, the NumLock-off set. */
const NumpadTranslations_NumLockOff = {
    [KeyTable.XK_KP_Home]: KeyTable.XK_Home,
    [KeyTable.XK_KP_Up]: KeyTable.XK_Up,
    [KeyTable.XK_KP_Page_Up]: KeyTable.XK_Page_Up,
    [KeyTable.XK_KP_Prior]: KeyTable.XK_Prior,
    [KeyTable.XK_KP_Left]: KeyTable.XK_Left,
    [KeyTable.XK_KP_Begin]: KeyTable.XK_Clear,
    [KeyTable.XK_KP_Right]: KeyTable.XK_Right,
    [KeyTable.XK_KP_End]: KeyTable.XK_End,
    [KeyTable.XK_KP_Down]: KeyTable.XK_Down,
    [KeyTable.XK_KP_Page_Down]: KeyTable.XK_Page_Down,
    [KeyTable.XK_KP_Next]: KeyTable.XK_Next,
    [KeyTable.XK_KP_Insert]: KeyTable.XK_Insert,
    [KeyTable.XK_KP_Delete]: KeyTable.XK_Delete,
    [KeyTable.XK_KP_Enter]: KeyTable.XK_Return,
};

/** Keypad keysyms sent as the main keys whatever the server presses: which
 *  character the pad's decimal key types is up to the layout there, and `=` and
 *  the space have no key on its pad. */
const KEYPAD_CHARACTERS = [KeyTable.XK_KP_Decimal, KeyTable.XK_KP_Separator, KeyTable.XK_KP_Equal, KeyTable.XK_KP_Space];

/** Event-to-keysym resolution, with what the browser engines do differently. */
const KeyboardUtil = {
    /**
     * Physical key code of an event, derived from the legacy `keyCode` and
     * location where the engine reports no `code`.
     * @param evt
     * @returns A `KeyboardEvent.code` value, or `Unidentified`.
     */
    getKeyCode: function(evt: KeyboardEvent): string {
        if (evt.code) {
            switch (evt.code) {
                case 'OSLeft': return 'MetaLeft';
                case 'OSRight': return 'MetaRight';
            }
            return evt.code;
        }
        if (evt.keyCode in vkeys) {
            let code = vkeys[evt.keyCode];
            if (browser.isMac() && (code === 'ContextMenu')) {
                code = 'MetaRight';
            }
            if (evt.location === 2) {
                switch (code) {
                    case 'ShiftLeft': return 'ShiftRight';
                    case 'ControlLeft': return 'ControlRight';
                    case 'AltLeft': return 'AltRight';
                }
            }
            if (evt.location === 3) {
                switch (code) {
                    case 'Delete': return 'NumpadDecimal';
                    case 'Insert': return 'Numpad0';
                    case 'End': return 'Numpad1';
                    case 'ArrowDown': return 'Numpad2';
                    case 'PageDown': return 'Numpad3';
                    case 'ArrowLeft': return 'Numpad4';
                    case 'ArrowRight': return 'Numpad6';
                    case 'Home': return 'Numpad7';
                    case 'ArrowUp': return 'Numpad8';
                    case 'PageUp': return 'Numpad9';
                    case 'Enter': return 'NumpadEnter';
                }
            }
            return code;
        }
        return 'Unidentified';
    },

    /**
     * Logical key of an event, derived from the code or the character where
     * the engine reports no usable `key`.
     * @param evt
     * @returns A `KeyboardEvent.key` value, or `Unidentified`.
     */
    getKey: function(evt: KeyboardEvent): string {
        if ((evt.key !== undefined) && (evt.key !== 'Unidentified')  && (evt.key !== 'Dead')) {
            switch (evt.key) {
                case 'OS': return 'Meta';
                case 'LaunchMyComputer': return 'LaunchApplication1';
                case 'LaunchCalculator': return 'LaunchApplication2';
                case 'UIKeyInputUpArrow': return 'ArrowUp';
                case 'UIKeyInputDownArrow': return 'ArrowDown';
                case 'UIKeyInputLeftArrow': return 'ArrowLeft';
                case 'UIKeyInputRightArrow': return 'ArrowRight';
                case 'UIKeyInputEscape': return 'Escape';
            }
            if ((evt.key === '\x00') && (KeyboardUtil.getKeyCode(evt) === 'NumpadDecimal')) {
                return 'Delete';
            }
            return evt.key;
        }
        const code = KeyboardUtil.getKeyCode(evt);
        if (code in fixedkeys) {
            return fixedkeys[code];
        }
        if (evt.charCode) {
            return String.fromCharCode(evt.charCode);
        }
        return 'Unidentified';
    },

    /**
     * Keysym of an event: named keys through `DOMKeyTable` by location, single
     * characters through `Keysyms`. The location is corrected where engines
     * misreport it: Safari on Mojave and Chrome on Linux report MetaRight at
     * location 0, and Numpad Clear with NumLock on is the standard-location
     * Clear. Option reports `Meta` on macOS and maps to Meta_L/R there only;
     * on Linux that remap would break xkb Ctrl/Alt swaps.
     * @param evt
     * @returns
     */
    getKeysym: function(evt: KeyboardEvent): number | null {
        const key = KeyboardUtil.getKey(evt);
        if (key === 'Unidentified') {
            return null;
        }

        if (key in DOMKeyTable) {
            let location = evt.location;
            if ((browser.isSafari() && key === 'Meta' && location === 0) ||
                (browser.isChrome() && key === 'Meta' && location === 0 && KeyboardUtil.getKeyCode(evt) === 'MetaRight')) {
                location = 2;
            }

            if ((key === 'Clear') && (location === 3)) {
                let code = KeyboardUtil.getKeyCode(evt);
                if (code === 'NumLock') {
                    location = 0;
                }
            }
            if ((location === undefined) || (location > 3)) {
                location = 0;
            }
            if (key === 'Meta' && (browser.isMac() || browser.isIOS())) {
                let code = KeyboardUtil.getKeyCode(evt);
                if (code === 'AltLeft') { return KeyTable.XK_Meta_L; }
                if (code === 'AltRight') { return KeyTable.XK_Meta_R; }
            }
            if (key === 'Clear') {
                let code = KeyboardUtil.getKeyCode(evt);
                if (code === 'NumLock') { return KeyTable.XK_Num_Lock; }
            }
            if (browser.isWindows()) {
                switch (key) {
                    case 'Zenkaku': case 'Hankaku': return KeyTable.XK_Zenkaku_Hankaku;
                    case 'Romaji': case 'KanaMode': return KeyTable.XK_Romaji;
                }
            }
            return DOMKeyTable[key][location];
        }

        if (key.length !== 1) {
            return null;
        }
        const codepoint = key.charCodeAt(0);
        if (codepoint) {
            return Keysyms.lookup(codepoint);
        }
        return null;
    },

    /**
     * Keysym from the physical key code, for a shortcut chord whose logical
     * key an IME swallowed (keyCode 229, key `Process`) or a non-Latin layout
     * localized. Shortcuts match on the base level keysym, so letters map
     * lowercase; covers letters, digits, punctuation, and the non-printable
     * keys common shortcuts use.
     * @param code
     * @returns
     */
    getKeysymFromCode: function(code: string): number | null {
        if (!code) return null;
        if (/^Key[A-Z]$/.test(code)) {
            return Keysyms.lookup(code.charCodeAt(3) + 32);
        }
        if (/^Digit[0-9]$/.test(code)) {
            return Keysyms.lookup(code.charCodeAt(5));
        }
        const fkey = /^F([1-9]|1[0-2])$/.exec(code);
        if (fkey) {
            return KeyTable.XK_F1 + (Number.parseInt(fkey[1], 10) - 1);
        }
        const punct: Record<string, number> = {
            'Minus': 0x2d, 'Equal': 0x3d, 'BracketLeft': 0x5b, 'BracketRight': 0x5d,
            'Backslash': 0x5c, 'Semicolon': 0x3b, 'Quote': 0x27, 'Backquote': 0x60,
            'Comma': 0x2c, 'Period': 0x2e, 'Slash': 0x2f, 'Space': 0x20,
        };
        if (code in punct) {
            return Keysyms.lookup(punct[code]);
        }
        const special: Record<string, number> = {
            'Tab': KeyTable.XK_Tab, 'Enter': KeyTable.XK_Return,
            'Backspace': KeyTable.XK_BackSpace, 'Delete': KeyTable.XK_Delete,
            'Escape': KeyTable.XK_Escape, 'Insert': KeyTable.XK_Insert,
            'Home': KeyTable.XK_Home, 'End': KeyTable.XK_End,
            'PageUp': KeyTable.XK_Page_Up, 'PageDown': KeyTable.XK_Page_Down,
            'ArrowUp': KeyTable.XK_Up, 'ArrowDown': KeyTable.XK_Down,
            'ArrowLeft': KeyTable.XK_Left, 'ArrowRight': KeyTable.XK_Right,
        };
        if (code in special) {
            return special[code];
        }
        return null;
    }
};

/** Stops propagation and the default action of an event. */
const _stopEvent = function (e: Event): void {
    e.stopPropagation();
    e.preventDefault();
};


/**
 * Captures input on the stream element and sends it to the server.
 *
 * One instance is live per page: `attach` detaches any previous one. Hotkeys:
 * Ctrl+Shift+M opens the dashboard menu (`onmenuhotkey`), with Alt it leads
 * the keyboard there and back (with Command as well on a Mac, where
 * VoiceOver takes the chord with Option), Ctrl+Shift+F enters
 * plain fullscreen (`onfullscreenhotkey`, `enterFullscreen` by default),
 * Ctrl+Shift+X toggles gaming mode (`ongaminghotkey`, `toggleGamingMode` by
 * default), Ctrl+Shift+G toggles the gamepad overlay (`ongamepadhotkey`), and
 * Ctrl+Shift+Click takes pointer lock; `shortcutsEnabled` false passes every
 * one of them to the session instead. Three quick Escape presses in a row
 * also leave gaming mode (`_escapeHatch`), whatever that flag says. Elements carrying the
 * `allow-native-input` class keep native keyboard and touch handling.
 */
export class Input {
    /** The one attached input context; a second attach detaches the first. */
    static _attachedInstance: Input | null = null;
    element!: HTMLElement;
    send!: ((message: string) => void);
    sendMotion!: ((message: string) => void) | null;
    motionBacklog!: (() => number) | null;
    _pointerSeq!: number;
    _isSidebarOpen!: boolean;
    isSharedMode!: boolean;
    controllerSlots!: number[] | null;
    playerIndex!: number;
    cursorDiv!: HTMLCanvasElement;
    cursorImg!: CanvasRenderingContext2D;
    _unwatchCursor!: (() => void) | null;
    cursorHotspot!: { x: number; y: number; };
    _cursorImageBitmap!: ImageBitmap | null;
    _rawHotspotX!: number;
    _rawHotspotY!: number;
    use_browser_cursors!: boolean;
    _latestMouseX!: number;
    _latestMouseY!: number;
    _mousePointer!: PointerEvent | null;
    displayId!: string;
    _echo!: { display: string; x: number; y: number; scale: number; seq: number; maxX: number; maxY: number; } | null;
    _serverCaret!: { x: number; y: number; w: number; h: number; } | null;
    _anchor!: { x: number; y: number; line: number; } | null;
    _paddedFor!: [number, number];
    _echoDeltas!: EchoDelta[];
    _echoComposited!: boolean;
    fingerScroll!: boolean;
    pen!: boolean;
    /** Whether the session takes fingers as contacts (`setTouch`). */
    touch!: boolean;
    /** The stream position of each finger that is down as a contact, by the touch's identifier. */
    _fingers!: Map<number, [x: number, y: number]>;
    _fingersTimer!: ReturnType<typeof setTimeout> | null;
    gamepadMotion!: boolean;
    /** Whether the device has reported motion, which makes the touch gamepad's pad a pad with motion. */
    _motionSeen!: boolean;
    _motionListener!: ((event: DeviceMotionEvent) => void) | null;
    _motionAsk!: (() => void) | null;
    _fingerScrollTimer!: ReturnType<typeof setTimeout> | null;
    _fingerScrollAt!: number;
    _echoTimer!: ReturnType<typeof setTimeout> | null;
    _echoAsking!: boolean;
    useCssScaling!: boolean;
    _streamDensity!: number | null;
    m!: PointerMath | null;
    _layout!: DisplayLayout | null;
    _onPicture!: boolean;
    _anchorX!: number | null;
    _anchorY!: number | null;
    _chromeInsetX!: number | null;
    _chromeInsetY!: number | null;
    _sampleClientX!: number;
    _sampleClientY!: number;
    _sampleAnchorX!: number;
    _sampleAnchorY!: number;
    _geometryTimer!: ReturnType<typeof setInterval> | null;
    buttonMask!: number;
    gamepadManager!: GamepadManager | null;
    _gamepadAnnounced!: Record<number, number>;
    gamepadRumble!: boolean;
    x!: number;
    y!: number;
    _relCarryX!: number;
    _relCarryY!: number;
    _pointerScaleFrame!: { x: number; y: number; } | null;
    _pendingMove!: { mtype: string; x: number; y: number; buttonMask: number; pen?: string } | null;
    _moveFlushScheduled!: boolean;
    _lastMotionSend!: number;
    _rawMotionSeen!: boolean;
    _rawPositions!: boolean | null;
    _framed!: boolean;
    _rawEvents!: PointerEvent[];
    _frameEvents!: PointerEvent[];
    _frameSentTime!: number;
    /** The menu hotkey was pressed; `keyboard` where Alt, or Command on a Mac, asks for the keyboard to go to the menu. */
    onmenuhotkey!: ((keyboard: boolean) => void) | null;
    gamingMode!: boolean;
    _fullscreenKeyboardLock!: boolean;
    shortcutsEnabled!: boolean;
    _escapePresses!: number;
    _lastEscapeAt!: number;
    ongamingmode!: ((active: boolean) => void) | null;
    onnotice!: ((code: string, text: string) => void) | null;
    onfullscreenhotkey!: (() => void);
    ongaminghotkey!: (() => void);
    ongamepadhotkey!: (() => void) | null;
    /** Told when held keys were all released at once, their keyups not coming. */
    onkeysreleased!: (() => void) | null;
    ongamepadconnected!: ((gamepadId: string) => void) | null;
    ongamepaddisconnected!: (() => void) | null;
    listeners!: (ListenerRecord | null)[];
    listeners_context!: (ListenerRecord | null)[];
    _queue!: Queue<number>;
    _primaryAsSecondary!: boolean;
    _controlClickHeld!: boolean;
    _allowThreshold!: boolean;
    _wheelClassified!: boolean;
    _smallestDeltaY!: number;
    _smallestLineDeltaY!: number;
    _scrollMagnitude!: number;
    _wheelAccumY!: number;
    _wheelDirY!: 'up' | 'down' | null;
    _wheelAccumX!: number;
    _wheelDirX!: 'left' | 'right' | null;
    _pinchCarry!: number;
    _lastWheelEventTs!: number;
    cursorScaleFactor!: number | null;
    _cursorBase64Data!: string | null;
    _guacKeyboardID!: number;
    _EVENT_MARKER!: `_GUAC_KEYBOARD_HANDLED_BY_${number}`;
    _keyDownList!: Record<string, number>;
    _keyHeartbeatTimer!: ReturnType<typeof setInterval> | null;
    _KEY_HEARTBEAT_INTERVAL!: number;
    _altGrArmed!: boolean;
    _altGrTimeout!: ReturnType<typeof setTimeout> | null;
    /** Lets go of the Control a pinch holds once its steps stop (`_sendZoomNotches`). */
    _zoomControlTimer: ReturnType<typeof setTimeout> | undefined;
    _altGrCtrlTime!: number;
    _isSynth!: boolean;
    _altKeysymByCode!: Map<string, number | null>;
    isComposing!: boolean;
    compositionString!: string;
    /** The box a preedit is shown in while `preeditOnPage` holds and there is one (`_showCompositionBox`). */
    _compositionBox!: HTMLElement | null;
    _suppressDeadComposition!: boolean;
    _suppressDeadCompositionArmedAt!: number;
    /** Whether a dead key waits for the character key after it (`_writesByKeypress`). */
    _afterDeadKey!: boolean;
    /** What each key of the client's layout writes unshifted, where the engine tells (`readLayoutKeys`). */
    _layoutKeys: ReadonlyMap<string, string> | null = null;
    /** The keydown last seen, where it left its text to the keypress events after it (`_handleKeyPress`), else null. */
    _writingKey!: { key: string; code: string; wrote?: boolean } | null;
    _pendingChord!: PendingChord | null;
    /** Code and time stamp of the keydown `_pendingChord` was last taken from. */
    _composedChordKey: string | undefined;
    _momentaryChordMods!: Set<number>;
    _momentaryChordModsTimer!: ReturnType<typeof setTimeout> | null;
    _chordKeySent!: boolean;
    _newestKey!: NewestKey | null;
    _keyRepeat!: KeyRepeat;
    _lastTextInputCommit!: { data: string; at: number } | null;
    keyboardInputAssist!: HTMLInputElement | null;
    _assistTyped!: string;
    _assistComposing!: boolean;
    _activeTouches!: Map<number, ActiveTouch>;
    _activeTouchIdentifier!: number | null;
    _joinedDrag!: { id: number; clientX: number; clientY: number } | null;
    _isTwoFingerGesture!: boolean;
    _twoFinger!: TwoFingerGesture | null;
    _gestureFingers!: number;
    _gestureLost!: boolean;
    _gestureTouches!: number;
    _TAP_THRESHOLD_DISTANCE_SQ!: number;
    _touchScrollMode!: boolean;
    _trackpadMode!: boolean;
    /** Whether the server streams a Windows desktop, where the cursor is drawn from shape updates and never composited into the frames. */
    _serverWindows!: boolean;
    /** Whether the server presses the numeric pad's own keys (`setKeypadKeys`). */
    _keypadKeys!: boolean;
    _trackpadTouches!: Map<number, TrackpadTouch>;
    _trackpadGestureMode!: string | null;
    _trackpadReleaseTimer!: ReturnType<typeof setTimeout> | null;
    _trackpadHandoffAt!: number;
    trackpadSpeed!: number;
    inputAttached!: boolean;
    /** The overlay's own inline `touch-action`, value and priority, while `_holdTouchAction` holds it at `none`; else null. */
    _touchActionBefore!: { value: string; priority: string } | null;
    _longPressTimer!: ReturnType<typeof setTimeout> | null;
    _longPressTouchIdentifier!: number | null;
    _longPressSince!: number;
    _sinkMirrors!: Record<string, HTMLElement | null>;
    _lastSinkRect!: DOMRect;
    _lastCursorDensity!: number | null;
    _cursorResizeObserver!: ResizeObserver;
    _cursorMutationObserver!: MutationObserver;
    /**
     * @param element Overlay element the stream input lands on; it also hosts IME composition.
     * @param send Sends one input protocol message to the server.
     * @param [isSharedMode=false] Viewer-only session: listeners are limited to suppressing touch defaults.
     * @param [playerIndex=0] Gamepad slot used while the server has assigned no controller slot.
     * @param [useCssScaling=false] Whether the stream is realized in CSS pixels, so no device pixel ratio applies.
     * @param [initialSlot=null] One-based controller slot assigned by the server,
     *     or the list of them a token holding several names.
     */
    constructor(element: HTMLElement, send: (message: string) => void, isSharedMode: boolean = false, playerIndex: number = 0,  useCssScaling: boolean = false, initialSlot: number | number[] | null = null) {
        this.element = element;
        this.send = send;
        /** Sends coalesced pointer motion where the transport has a channel that keeps no order for it, so a lost sample holds nothing behind it; null sends motion through `send` like every other message. */
        this.sendMotion = null;
        /** Bytes the transport still holds ahead of the next pointer motion message, or null where it cannot say. */
        this.motionBacklog = null;
        this._pointerSeq = 0;
        this._isSidebarOpen = false;
        this.isSharedMode = isSharedMode;
        /** The one-based slots the server assigned, in the order the pads take them, or null (`slotList`). */
        this.controllerSlots = slotList(initialSlot);
        this.playerIndex = playerIndex;
        this.cursorDiv = document.createElement('canvas');
        this.cursorDiv.style.position = 'fixed';
        this.cursorDiv.style.pointerEvents = 'none';
        this.cursorDiv.style.zIndex = '999999';
        this.cursorDiv.style.display = 'none';
        this.cursorDiv.style.left = '0px';
        this.cursorDiv.style.top = '0px';
        // Moved on every pointer move: a layer of its own repaints nothing under it.
        this.cursorDiv.style.willChange = 'transform';
        this.cursorImg = this.cursorDiv.getContext('2d')!;
        document.body.appendChild(this.cursorDiv);
        this._unwatchCursor = null;
        this.cursorHotspot = { x: 0, y: 0 };
        this._cursorImageBitmap = null;
        this._rawHotspotX = 0;
        this._rawHotspotY = 0;
        this.use_browser_cursors = false;
        this._latestMouseX = 0;
        this._latestMouseY = 0;
        /** The last frame-aligned pointer event that is not a pen's (`_mousePosition`). */
        this._mousePointer = null;
        /** The display this page renders, which the pointer echo names (`onPointerEcho`). */
        this.displayId = 'primary';
        /**
         * Trackpad mode's cursor: the last pointer echo, as
         * `{display, x, y, scale, seq}`, and each `[seq, dx, dy]` sent past it.
         * Outside that mode, where the other machine has the pointer while it
         * is not this page's (`onMachinePointer`).
         */
        this._echo = null;
        this._echoDeltas = [];
        /** The remote text caret on this page's display, in server pixels (`onCaret`). */
        this._serverCaret = null;
        /** Where on the overlay its caret lies, as shares of its size, and the caret's line (`_padToAnchor`). */
        this._anchor = null;
        /** The overlay's size that its padding was made for. */
        this._paddedFor = [0, 0];
        /** Whether this page has the server composite the cursor, where no echo came. */
        this._echoComposited = false;
        /** Whether the session takes a touchpad's scroll as a finger's (`setFingerScroll`). */
        this.fingerScroll = false;
        this.pen = false;
        this.touch = false;
        this._fingers = new Map();
        this._fingersTimer = null;
        this.gamepadMotion = false;
        this._motionSeen = false;
        this._motionListener = null;
        this._motionAsk = null;
        this._fingerScrollTimer = null;
        /** When the stroke under way sent its last travel (`_fingerEndMs`). */
        this._fingerScrollAt = 0;
        this._echoTimer = null;
        this._echoAsking = false;
        this.useCssScaling = useCssScaling;
        this._streamDensity = null;
        this.m = null;
        this._layout = null;
        /** Whether the pointer was on the picture when a button went down, or has been since (`_mapToLayout`). */
        this._onPicture = false;
        // Viewport origin on the desktop, and the same relative to the browser
        // window; both null until two events have agreed on one.
        this._anchorX = null;
        this._anchorY = null;
        this._chromeInsetX = null;
        this._chromeInsetY = null;
        this._sampleClientX = -1e9;
        this._sampleClientY = -1e9;
        this._sampleAnchorX = Number.NaN;
        this._sampleAnchorY = Number.NaN;
        this._geometryTimer = null;
        this.buttonMask = 0;
        this.gamepadManager = null;
        /** Per slot position, the server slot a `js,c` was last sent on, which a `js,d` releases (`_gamepadActive`). */
        this._gamepadAnnounced = {};
        /** Pads play the rumble the server relays (`setGamepadRumble`). */
        this.gamepadRumble = true;
        this.x = 0;
        this.y = 0;
        this._relCarryX = 0;
        this._relCarryY = 0;
        this._pointerScaleFrame = null;
        this._pendingMove = null;
        this._moveFlushScheduled = false;
        /** When the last pointer motion message went out (`performance.now()`). */
        this._lastMotionSend = -Infinity;
        /** Whether a `pointerrawupdate` has sent motion the next frame-aligned move event also reports. */
        this._rawMotionSeen = false;
        /** Whether the page is in a frame. */
        this._framed = window.self !== window.top;
        /**
         * Whether `pointerrawupdate` positions are taken: always in a top-level
         * page, and in a frame while the engine shows them right there
         * (`_checkRawPositions`), null until it has.
         */
        this._rawPositions = this._framed ? null : true;
        /** In a frame, the raw updates outside pointer lock no older than their pointer's last `pointermove`, for that check. */
        this._rawEvents = [];
        /** Likewise the `pointermove`s no older than their pointer's last raw update. */
        this._frameEvents = [];
        /** The time of the last `pointermove` in a frame whose motion the frame-aligned events carried. */
        this._frameSentTime = Number.NaN;
        this.onmenuhotkey = null;
        this.gamingMode = false;
        /** The browser holds the keys for this fullscreen (`_gamingFullscreenOptions`). */
        this._fullscreenKeyboardLock = false;
        this.shortcutsEnabled = true;
        this._escapePresses = 0;
        this._lastEscapeAt = 0;
        this.ongamingmode = null;
        this.onnotice = null;
        this.onfullscreenhotkey = this.enterFullscreen;
        this.ongaminghotkey = this.toggleGamingMode;
        this.ongamepadhotkey = null;
        this.onkeysreleased = null;
        this.ongamepadconnected = null;
        this.ongamepaddisconnected = null;
        this.listeners = [];
        this.listeners_context = [];
        this._queue = new Queue();
        /** A press reported as the secondary button is the primary's, and so is its release (`_pressedButton`). */
        this._primaryAsSecondary = false;
        /** A Control-click that went out as the secondary button is held (`_takesControlClick`). */
        this._controlClickHeld = false;
        /**
         * Whether wheel input is classified as a trackpad, which takes a fixed
         * 100px notch (`_wheelNotches`). Starts true until the detector has its
         * samples: a wheel taken for a trackpad loses nothing but the notch
         * size of its first few clicks, whereas a trackpad taken for a wheel
         * would emit its gesture's opening deltas as scroll clicks.
         */
        this._allowThreshold = true;
        /** Whether the detector has had its samples since the last wheel reset. */
        this._wheelClassified = false;
        this._smallestDeltaY = 10000;
        this._smallestLineDeltaY = 10000;
        this._scrollMagnitude = 10;
        /**
         * Fractional-notch accumulators, one per wheel axis: a fast discrete
         * wheel keeps every notch, and the sub-notch remainder carries forward.
         */
        this._wheelAccumY = 0;
        this._wheelDirY = null;
        this._wheelAccumX = 0;
        this._wheelDirX = null;
        /** Fraction of a zoom notch a touchpad pinch has carried (`_pinchWheel`). */
        this._pinchCarry = 0;
        /**
         * Last wheel event time, driving the idle reset of the learned notch
         * quantums: the smallest-delta learning only holds within one device's
         * scroll session (a trackpad's 1-10px deltas would divide a later
         * mouse wheel's 120px detents), and a device switch always has an
         * idle gap.
         */
        this._lastWheelEventTs = 0;
        this.cursorScaleFactor = null;
        this._cursorBase64Data = null;

        this._guacKeyboardID = Input._nextGuacID++;
        this._EVENT_MARKER = `_GUAC_KEYBOARD_HANDLED_BY_${this._guacKeyboardID}`;

        /** `event.code` to keysym for every key held server-side. */
        this._keyDownList = {};
        /** While any key is held, repeats the held keysyms so the server can release a key whose keyup was lost. */
        this._keyHeartbeatTimer = null;
        this._KEY_HEARTBEAT_INTERVAL = 100;
        this._altGrArmed = false;
        this._altGrTimeout = null;
        this._altGrCtrlTime = 0;

        this._isSynth = false;
        /**
         * Keysym this client resolved each held Alt-position key to. Kept
         * apart from `_keyDownList` because the right Option's keysym is sent
         * momentarily, and the role has to outlive the send.
         */
        this._altKeysymByCode = new Map();
        this.isComposing = false;
        this.compositionString = "";
        this._compositionBox = null;
        /** True while suppressing a macOS Option dead-key composition under `macOptionAsAlt`. */
        this._suppressDeadComposition = false;
        /** Timestamp of a macOS Option dead-key keydown that may trigger a composition immediately after. */
        this._suppressDeadCompositionArmedAt = 0;
        this._afterDeadKey = false;
        this._writingKey = null;
        /** Shortcut chord that arrived mid-composition, held until the commit lands so it applies after the text. */
        this._pendingChord = null;
        /**
         * Modifiers pressed momentarily around a self-contained chord (they
         * bypass `_keyDownList`), kept briefly so the text echo suppression
         * still sees the chord.
         */
        this._momentaryChordMods = new Set();
        this._momentaryChordModsTimer = null;
        /** Whether the last keydown sent a key under a chord modifier, so the text echo that may follow it is a duplicate (`_chordEchoPending`). */
        this._chordKeySent = false;
        /** The last key pressed, autorepeats aside, and whether it is held as a chord key (`_noteKeyPress`). */
        this._newestKey = null;
        /** The OS autorepeat this session has shown, which tells a chord key still held from one whose keyup was lost (`_doubtChordKey`). */
        this._keyRepeat = { writing: false, other: false, delay: null, interval: null };
        /** Last textInput commit, so a compositionend carrying the same text right after stays clear-only (Blink chains both). */
        this._lastTextInputCommit = null;
        this.keyboardInputAssist = elementByTag('keyboard-input-assist', 'input');
        /** The assist field's value as last typed on the server. */
        this._assistTyped = "";
        /** Whether the composition in progress is in the assist field. */
        this._assistComposing = false;

        this._activeTouches = new Map();
        this._activeTouchIdentifier = null;
        /** A direct-touch drag a second finger joined, its button still held, and where its finger was then (`_endTouchDrag`); else null. */
        this._joinedDrag = null;
        this._isTwoFingerGesture = false;
        /** The scroll or pinch in progress (`_twoFingerStart`): two fingers in either touch mode, or one under `setTouchScrollMode`; else null. */
        this._twoFinger = null;
        /**
         * The most fingers down at once in the direct touch under way, from its first finger down to its last up.
         * From the second finger on, no finger of it presses the left button or long-presses: browsers end a
         * multi-finger touch with one touchend per finger, so the finger still down after the first lift is
         * the gesture's, not a new touch.
         */
        this._gestureFingers = 0;
        /** Whether the browser canceled the finger the direct touch under way belonged to: it sends nothing more until every finger is up. */
        this._gestureLost = false;
        /** How many touches have landed in the direct touch under way. */
        this._gestureTouches = 0;
        this._TAP_THRESHOLD_DISTANCE_SQ = 10*10;
        /** Whether a one-finger drag in direct touch scrolls rather than drags (`setTouchScrollMode`). */
        this._touchScrollMode = false;
        this._trackpadMode = false;
        this._serverWindows = false;
        this._keypadKeys = false;
        this._trackpadTouches = new Map();
        this._trackpadGestureMode = null;
        /** Pending release of the button a trackpad tap pressed; a touch landing before it fires drags. */
        this._trackpadReleaseTimer = null;
        /** When a multi-finger trackpad gesture last dropped to one finger, for `TRACKPAD_HANDOFF_MS`. */
        this._trackpadHandoffAt = -Infinity;
        /** The dashboards' trackpad speed, scaling the accelerated travel (`setTrackpadSpeed`). */
        this.trackpadSpeed = 1;
        this.inputAttached = false;
        this._touchActionBefore = null;
    }

    /** Sets whether this is a viewer-only session. */
    setSharedMode(enabled: boolean): void {
        this.isSharedMode = !!enabled;
    }

    /**
     * Assigns the one-based controller slot the server gave this client, or
     * the list of them, and announces the pads that drive them there: a `js,c`
     * sent before the slot was known was refused by the server's slot gate,
     * which left the pad unassociated.
     * @param newSlot
     */
    updateControllerSlot(newSlot: number | number[] | null | undefined): void {
        const slots = slotList(newSlot);
        if (String(slots) === String(this.controllerSlots)) return;
        console.log(`Input class: Controller slots updated to: ${slots}`);
        this.controllerSlots = slots;
        if (this.gamepadManager) {
            this.gamepadManager.setSlotCount(slots ? slots.length : 1);
            this.gamepadManager.reannounce();
        }
    }
    /** Tracks the dashboard's `sidebarVisibilityChanged` message so gamepad state is only mirrored while it is open. */
    _handleVisibilityMessage(event: MessageEvent<{ type?: unknown; isOpen?: unknown } | null>): void {
        if (event.origin !== window.location.origin) return;
        const message = event.data;
        if (typeof message === "object" && message !== null && message.type === 'sidebarVisibilityChanged') {
            this._isSidebarOpen = !!message.isOpen;
        }
    }

    static _nextGuacID = 0;

    /**
     * Whether pointer lock asks for raw movement: the `raw_pointer_motion`
     * setting, which the core resolves and pushes through `setRawPointerMotion`.
     * Until it does, the platform decides: off on macOS, where the engine grants
     * the option instead of refusing it and nothing replaces the acceleration
     * curve it takes away. The client scales a locked delta by the stream box
     * and quantizes it (`_relativeToServer`), but that gain is the same at every
     * speed, so the slow motion the curve used to expand now covers far less of
     * the remote screen and the pointer feels heavy. Windows grants it as well
     * and is left on it: raw deltas are what pointer lock is for, and nobody has
     * reported the same there.
     */
    static rawPointerMotion = !browser.isMacDesktop();

    /**
     * Whether a macOS Command chord reaches the session as its Control chord:
     * the `mac_cmd_as_ctrl` setting, which the core pushes through
     * `setMacCmdAsCtrl`. On by default, so Cmd+C copies in the remote
     * application the way it does locally. Off sends Command as the Super it
     * physically is, which is what a session whose window manager takes Super
     * as its own modifier needs: remapped, its Cmd+Return arrives as
     * Ctrl+Return and its Cmd+C interrupts the foreground program.
     */
    static macCmdAsCtrl = true;

    /**
     * Whether a macOS Control-click reaches the session as the right click it
     * is on the Mac: the `mac_ctrl_click_as_right_click` setting, which the
     * core pushes through `setMacCtrlClickAsRightClick`. Off by default, which
     * sends the press as the hand made it, Control held and the primary button
     * (`_pressedButton`), what an application that binds Ctrl+click needs. On,
     * it goes out as a plain secondary click, so the session's context menus
     * open the way the Mac's own do, and a Ctrl+click can no longer be sent.
     */
    static macCtrlClickAsRightClick = false;

    /**
     * Whether the keyboard is taken as keys only: the `keyboard_keys_only`
     * setting, which the core pushes through `setKeysOnly`. The overlay is the
     * focused text field the client's input method composes in, and a text
     * helper of the client desktop that acts on a held key (an input method,
     * a hold-for-accents popup) takes the key there before the page hears its
     * repeats, so a letter held to walk does nothing. On, the overlay is
     * read-only (`_applyKeysOnly`): no helper is offered a key, `keydown` and `keyup` still
     * reach the page, and a held key repeats into the session. Off by
     * default, since read-only also ends composition through a client input
     * method; a soft keyboard types into the assist field either way.
     */
    static keysOnly = false;

    /**
     * Whether a preedit is shown on the page rather than typed into the
     * remote program: the `ime_preedit` setting at `page`, which the core
     * pushes through `setPreeditOnPage`. Streamed as keys, the preedit is
     * acted on there: a program that completes inline selects the rest of a
     * word after each letter, so the BackSpace that takes the preedit back at
     * the commit removes the completion and a letter stays in front of the
     * commit, and an editor in a command mode or a game takes the letters and
     * BackSpaces as commands. On the page the program meets only the commit.
     * Off by default: the program draws the preedit at its own caret, where
     * the page's box can stand only at a caret the session reports, or else
     * at the last click. The assist field streams its text either way.
     */
    static preeditOnPage = false;

    /**
     * Whether an Apple client's Option keys reach the session as `Alt_L` and
     * `Alt_R` rather than as macOS level-3 composition: the `mac_option_as_alt`
     * setting, which the core pushes through `setMacOptionAsAlt`. Off by
     * default, so Option+key composes special characters and dead-key accents
     * from the client layout. On, both Option keys emit Alt and Option chords
     * (including dead keys such as Option+E on US layouts and ASCII Option
     * symbols on international layouts) arrive as Alt shortcuts.
     */
    static macOptionAsAlt = false;

    /**
     * Set the first time an engine refuses raw movement, so the option costs one
     * refused request per page whatever the setting says.
     */
    static _rawMotionRefused = false;

    /** Set once the page has been told that nothing holds Escape in gaming mode. */
    static _keyboardLockNoticed = false;

    /** Whether the next lock request asks for raw movement. */
    static _asksRawMotion(): boolean {
        return Input.rawPointerMotion && !Input._rawMotionRefused;
    }

    /**
     * Whether the engine's own record of where the viewport sits on the
     * screen puts it at the window's origin, as a fullscreen viewport sits.
     * Only Gecko exposes that record (`mozInnerScreenX`/`mozInnerScreenY`),
     * and only Gecko needs it: under pointer lock it warps the pointer to the
     * viewport's center through that record and measures the next movement
     * from there, while the record trails a fullscreen transition by the
     * toolbars the transition collapses, so a lock taken meanwhile adds their
     * height to its first movement. Elsewhere the viewport counts as placed.
     * @returns
     */
    static _viewportSettled(): boolean {
        const x = window.mozInnerScreenX, y = window.mozInnerScreenY;
        if (typeof x !== 'number' || typeof y !== 'number') return true;
        return Math.abs(x - window.screenX) < 1 && Math.abs(y - window.screenY) < 1;
    }

    /** Sees to the page-drawn cursor where the browser takes its canvas' context back (lib/lost-canvas.ts). */
    _mendCursor(): void {
        const { cursorDiv, cursorImg } = this;
        this._unwatchCursor?.();
        this._unwatchCursor = mendLostCanvas(cursorDiv, () => isLost2d(cursorImg), () => this._drawAndScaleCursor(), (): void => {
            this.cursorDiv = anewCanvas(cursorDiv);
            this.cursorImg = this.cursorDiv.getContext('2d')!;
            cursorDiv.replaceWith(this.cursorDiv);
            this._mendCursor();
            this._drawAndScaleCursor();
        });
    }

    /** Paints the server cursor at the displayed stream scale and rebases its hotspot into CSS pixels. */
    _drawAndScaleCursor(): void {
        if (!this._cursorImageBitmap) {
            return;
        }
        const dpr = this._cursorDensity();
        const img = this._cursorImageBitmap;
        this.cursorDiv.width = img.width;
        this.cursorDiv.height = img.height;
        this.cursorDiv.style.width = `${img.width / dpr}px`;
        this.cursorDiv.style.height = `${img.height / dpr}px`;
        this.cursorImg.clearRect(0, 0, img.width, img.height);
        this.cursorImg.drawImage(img, 0, 0);
        this.cursorHotspot.x = this._rawHotspotX / dpr;
        this.cursorHotspot.y = this._rawHotspotY / dpr;
        if (this._trackpadMode || this._echo) {
            this._placeEchoCursor();
        } else {
            this._updateCursorPosition(this._latestMouseX, this._latestMouseY);
        }
    }

    /** Hides the page-drawn cursor when a press lands outside the stream. */
    _handleOutsideClick(event: MouseEvent | TouchEvent): void {
        if (!this.use_browser_cursors && !this._trackpadMode && !this.element.contains(nodeOr(event.target))) {
            this.cursorDiv.style.display = 'none';
        }
    }
    /** Moves the page-drawn cursor so its hotspot sits at a client position. */
    _updateCursorPosition(clientX: number, clientY: number): void {
        if (this.cursorDiv.style.display !== 'none') {
            const newX = clientX - this.cursorHotspot.x;
            const newY = clientY - this.cursorHotspot.y;
            this.cursorDiv.style.transform = `translate(${newX}px, ${newY}px)`;
        }
    }

    /** Cursor `image-set()` function name or null, probed once since `CSS.supports` parses the multi-KB value. */
    static _cursorImageSetFn: string | null | undefined;

    /** Probes and caches which `image-set()` spelling the engine accepts in `cursor`. */
    _cursorImageSetFunction(): string | null {
        if (Input._cursorImageSetFn === undefined) {
            Input._cursorImageSetFn = null;
            if (typeof CSS !== 'undefined' && CSS.supports) {
                for (const fn of ['image-set', '-webkit-image-set']) {
                    if (CSS.supports('cursor', `${fn}(url("data:image/png;base64,") 2x) 0 0, default`)) {
                        Input._cursorImageSetFn = fn;
                        break;
                    }
                }
            }
        }
        return Input._cursorImageSetFn;
    }

    /**
     * Applies the server cursor as a CSS cursor. The PNG is in remote device
     * pixels but CSS cursors render one image pixel per CSS pixel, so the
     * displayed stream density is declared through `image-set()`
     * and the hotspot rebased into CSS pixels, mirroring `_drawAndScaleCursor`;
     * a plain `url()` with the raw hotspot is the fallback where `image-set()`
     * is unsupported.
     */
    _updateBrowserCursor(): void {
        if (!this._cursorBase64Data) {
            this.element.style.setProperty('cursor', 'none', 'important');
            return;
        }
        const cursorUrl = `url("data:image/png;base64,${this._cursorBase64Data}")`;
        const dpr = this._cursorDensity();
        let cursorValue = `${cursorUrl} ${this._rawHotspotX} ${this._rawHotspotY}, default`;
        const imageSetFn = dpr !== 1 ? this._cursorImageSetFunction() : null;
        if (imageSetFn) {
            const hotX = Math.round(this._rawHotspotX / dpr);
            const hotY = Math.round(this._rawHotspotY / dpr);
            cursorValue = `${imageSetFn}(${cursorUrl} ${dpr}x) ${hotX} ${hotY}, default`;
        }
        this.element.style.setProperty('cursor', cursorValue, 'important');
    }

    /**
     * Decodes the base64 cursor PNG inline; the path is hot and a `fetch()` of
     * a data URL would add Response machinery for nothing.
     * @param b64
     * @returns
     */
    _cursorBitmapFromBase64(b64: string): Promise<ImageBitmap> {
        const bytes = Uint8Array.from(atob(b64), (c: string): number => c.charCodeAt(0));
        return createImageBitmap(new Blob([bytes], { type: 'image/png' }));
    }

    /**
     * Decodes the cursor for the canvas, for the shape the server sent last:
     * one that a later update replaced or hid while it decoded is dropped.
     * @param b64 The cursor's PNG, as `_cursorBase64Data` holds it.
     * @returns Whether the canvas has that shape to draw.
     */
    async _loadCursorBitmap(b64: string): Promise<boolean> {
        const bitmap = await this._cursorBitmapFromBase64(b64);
        if (this._cursorBase64Data !== b64) return false;
        this._cursorImageBitmap = bitmap;
        return true;
    }

    /**
     * Applies a cursor update from the server; an empty or null-handle update
     * hides the cursor. A new PNG invalidates the cached canvas bitmap even
     * while CSS renders it, so changing modes retains the current shape and
     * size. Trackpad mode always paints the canvas, at the pointer echo,
     * since no local pointer shows where the remote one is.
     * @param cursorData
     *     Base64 PNG and hotspot as the server sends them.
     */
    async updateServerCursor(cursorData: { curdata: string; handle: string | number; hotx: string | number; hoty: string | number }): Promise<void> {
        if (!cursorData.curdata ||
            Number.parseInt(String(cursorData.handle), 10) === 0)
        {
            this._cursorImageBitmap = null;
            this._cursorBase64Data = null;
            this.cursorDiv.style.display = 'none';
            if (this.use_browser_cursors) {
                this.element.style.setProperty('cursor', 'none', 'important');
            }
            return;
        }
        this._rawHotspotX = Number.parseInt(String(cursorData.hotx)) || 0;
        this._rawHotspotY = Number.parseInt(String(cursorData.hoty)) || 0;
        this._cursorBase64Data = cursorData.curdata;
        this._cursorImageBitmap = null;
        if (!this.inputAttached) {
            this.cursorDiv.style.display = 'none';
            this.element.style.cursor = 'auto';
            return;
        }
        if (this._trackpadMode) {
            if (await this._loadCursorBitmap(cursorData.curdata)) this._drawAndScaleCursor();
        } else {
            await this._showCursor();
        }
    }

    /**
     * Shows the server cursor outside trackpad mode: as the CSS cursor, or on
     * the canvas where that is set, and where the other machine has the pointer
     * (`onMachinePointer`), which no CSS cursor can show.
     */
    async _showCursor(): Promise<void> {
        if (this._trackpadMode || !this.inputAttached) return;
        if (this.use_browser_cursors && !this._echo) {
            this.cursorDiv.style.display = 'none';
            this._updateBrowserCursor();
        } else if (this._cursorImageBitmap) {
            this.element.style.setProperty('cursor', 'none', 'important');
            this.cursorDiv.style.display = 'block';
            this._drawAndScaleCursor();
        } else if (this._cursorBase64Data && await this._loadCursorBitmap(this._cursorBase64Data)) {
            await this._showCursor();
        }
    }

    /** Marks input as synthetic (tests), which disables the keydown stuck-modifier heal. */
    setSynth(isSynth: boolean): void {
        console.log(`Input: Synthetic mode ${isSynth ? 'enabled' : 'disabled'}.`);
        this._isSynth = isSynth;
    }

    /** Switches CSS-pixel scaling and re-derives the window math and cursor. */
    updateCssScaling(newUseCssScalingValue: boolean): void {
        if (this.useCssScaling !== newUseCssScalingValue) {
            console.log(`Input: Updating useCssScaling from ${this.useCssScaling} to ${newUseCssScalingValue}`);
            this.useCssScaling = newUseCssScalingValue;
            this._windowMath();
            this._refreshCursorScale();
        }
    }

    /**
     * Whether a keysym goes out as the numeric pad's own key, so that Alt codes
     * and programs that tell the pad from the main keys work. Not a digit under
     * Shift, which types nothing on Windows: a pad there has none, Shift turning
     * it into an arrow. Nor under Alt on a Windows page: that Windows makes the
     * character of the Alt code itself, and the page types it.
     * @param keysym
     * @returns
     */
    _sendsKeypadKey(keysym: number): boolean {
        if (!this._keypadKeys || KEYPAD_CHARACTERS.includes(keysym)) return false;
        if (keysym >= KeyTable.XK_KP_0 && keysym <= KeyTable.XK_KP_9
            && this._keysymHeld(KeyTable.XK_Shift_L, KeyTable.XK_Shift_R)) return false;
        return !(browser.isWindows() && this._keysymHeld(KeyTable.XK_Alt_L, KeyTable.XK_Alt_R));
    }

    /**
     * Sends a key press or release, translating keypad keysyms to their main
     * keyboard equivalents where the server does not press the pad's own keys
     * (`_sendsKeypadKey`), and tracks it in `_keyDownList` so the release
     * sends whatever the press did; a release for a code that is not held is
     * dropped. The server keeps a set of keysyms held, not a count of presses,
     * so a release whose keysym another held entry still holds (the user's
     * Control under a pinch's, `_sendZoomNotches`) only forgets its own entry:
     * sent, it would let go of the other's too.
     * @param keysym
     * @param code Physical `event.code`.
     * @param down
     */
    _sendKeyEvent(keysym: number | null, code: string, down: boolean): void {
        if (keysym === null) return;
        let finalKeysymToSend = keysym;
        if (this._sendsKeypadKey(keysym)) {
            // As it is.
        } else if (Object.prototype.hasOwnProperty.call(NumpadTranslations_NumLockOn, keysym)) {
            finalKeysymToSend = NumpadTranslations_NumLockOn[keysym];
        } else if (Object.prototype.hasOwnProperty.call(NumpadTranslations_NumLockOff, keysym)) {
            finalKeysymToSend = NumpadTranslations_NumLockOff[keysym];
        }
        if (down) {
            this._keyDownList[code] = finalKeysymToSend;
        } else {
            if (!(code in this._keyDownList)) {
                return;
            }
            finalKeysymToSend = this._keyDownList[code];
            delete this._keyDownList[code];
            if (this._newestKey?.code === code) this._trustChordKey(this._newestKey);
            if (this._keysymHeld(finalKeysymToSend)) return;
        }

        this.send((down ? "kd," : "ku,") + finalKeysymToSend);
        if (down) {
            this._noteChordKey(finalKeysymToSend, code);
            this._startKeyHeartbeat();
        } else if (Object.keys(this._keyDownList).length === 0) {
            this._stopKeyHeartbeat();
        }
    }

    /** Starts the `kh` heartbeat of held keysyms; it stops itself once nothing is held. */
    _startKeyHeartbeat(): void {
        if (this._keyHeartbeatTimer !== null) return;
        this._keyHeartbeatTimer = setInterval((): void => {
            const held = Object.values(this._keyDownList);
            if (held.length === 0) { this._stopKeyHeartbeat(); return; }
            this.send("kh," + held.join(","));
        }, this._KEY_HEARTBEAT_INTERVAL);
    }

    /** Stops the held-key heartbeat. */
    _stopKeyHeartbeat(): void {
        if (this._keyHeartbeatTimer !== null) {
            clearInterval(this._keyHeartbeatTimer);
            this._keyHeartbeatTimer = null;
        }
    }

    /**
     * Sends a press and release without touching `_keyDownList` or the
     * heartbeat, for momentary paths (unidentified text, ISO_Level3_Shift,
     * CapsLock, the Japanese toggles) that would otherwise churn the interval
     * per character. Never a keypad keysym, and released in the same call.
     * @param keysym
     */
    _sendMomentaryKey(keysym: number | null): void {
        if (keysym === null) return;
        this._noteChordKey(keysym);
        this.send("kd," + keysym);
        this.send("ku," + keysym);
    }

    /**
     * Records that a non-modifier key went out under a held or momentary
     * chord modifier, for `_chordEchoPending`. Held under shortcut modifiers
     * held server-side, the newest key keeps them as its owners, whose
     * release `_doubtChordKey` follows.
     * @param keysym
     * @param code Physical `event.code` of a key held in `_keyDownList`.
     */
    _noteChordKey(keysym: number, code?: string): void {
        if (_isChordModifierKeysym(keysym)) return;
        const newest = this._newestKey;
        if (newest && newest.code === code) newest.owners = null;
        if (!this._chordModifierHeld()) return;
        this._chordKeySent = true;
        if (!newest || !newest.trusted || newest.code !== code || !(code in this._keyDownList)) return;
        const owners = new Set<string>();
        for (const modCode in this._keyDownList) {
            const modState = MODIFIER_STATE_BY_CODE[modCode];
            if (modState && modState !== 'Shift') owners.add(modCode);
        }
        if (owners.size > 0) newest.owners = owners;
    }

    /**
     * Follows the OS autorepeat through a keydown, before anything handles
     * it. A press makes its key the newest, the one key the OS autorepeats
     * when a trusted event pressed it, and ends any doubt over the key before
     * it, whose autorepeat it took over, modifiers included (Windows
     * autorepeats a modifier pressed last). A trusted autorepeat with no
     * Control, Alt or Meta held shows the OS repeats keys of its kind, and a
     * trusted newest key's first autorepeat and the gaps between the next
     * measure the delay and the interval (`_keyRepeat`); a gap longer than
     * any OS offers is a stall and measures nothing.
     * @param event
     */
    _noteKeyPress(event: KeyboardEvent): void {
        const code = KeyboardUtil.getKeyCode(event);
        // On performance.now()'s clock, which the doubt's timer is set by.
        const now = performance.now();
        const at = event.timeStamp > 0 && event.timeStamp <= now ? event.timeStamp : now;
        const newest = this._newestKey;
        if (!event.repeat) {
            if (newest) this._trustChordKey(newest);
            this._newestKey = { code, down: at, trusted: event.isTrusted === true, repeat: null, owners: null, doubt: null };
            return;
        }
        if (!event.isTrusted) return;
        if (!event.ctrlKey && !event.altKey && !event.metaKey) {
            if (WRITING_KEY_CODE.test(code)) this._keyRepeat.writing = true;
            else this._keyRepeat.other = true;
        }
        if (!newest || !newest.trusted || newest.code !== code) return;
        const gap = at - (newest.repeat ?? newest.down);
        if (gap > 0 && gap <= KEY_REPEAT_SAMPLE_MAX_MS) {
            const repeat = this._keyRepeat;
            if (newest.repeat === null) repeat.delay = Math.max(repeat.delay ?? 0, gap);
            else repeat.interval = Math.max(repeat.interval ?? 0, gap);
        }
        newest.repeat = at;
    }

    /**
     * Moves the overlay's caret to a point of the page, by padding the
     * overlay rather than moving it, which keeps covering the stream. The
     * host's IME places its candidate window at the composition's caret, which
     * in an empty overlay is its top left corner, the stream's left edge, as
     * far as can be from the remote text caret, of which the page knows
     * nothing unless the session reports it (`onCaret`); otherwise the last
     * click on the stream is where a text field was most likely focused, and
     * its caret is. The caret's line is `line` tall, centered on the point.
     * Left alone while a composition runs, whose window would jump.
     * @param clientX
     * @param clientY
     * @param line The line's height in CSS pixels.
     */
    _anchorComposition(clientX: number, clientY: number, line: number = COMPOSITION_LINE_PX): void {
        const el = this.element;
        if (this.isComposing || !el || !el.style || typeof el.getBoundingClientRect !== 'function') return;
        const rect = el.getBoundingClientRect();
        if (!(rect.width > 0 && rect.height > 0)) return;
        this._anchor = { x: (clientX - rect.left) / rect.width, y: (clientY - rect.top) / rect.height, line };
        this._padToAnchor();
    }

    /**
     * Pads the overlay so its caret lies at `_anchor`, a share of its width
     * and height, which a resize keeps, during a composition too: padding
     * from a taller overlay would hold it at the old height, past the window,
     * and WebKit scrolls the focused field into view, the stream with it.
     */
    _padToAnchor(): void {
        const el = this.element;
        if (!this._anchor || !el || !el.style) return;
        const { line } = this._anchor;
        el.style.setProperty('box-sizing', 'border-box');
        // Measured without the padding, which the box is never smaller than.
        el.style.setProperty('padding', '0');
        const width = el.offsetWidth;
        const height = el.offsetHeight;
        const x = Math.min(Math.max(this._anchor.x * width, 0), Math.max(width - 1, 0));
        const top = Math.min(Math.max(this._anchor.y * height - line / 2, 0), Math.max(height - line, 0));
        el.style.setProperty('font-size', `${line * 2 / 3}px`);
        el.style.setProperty('line-height', `${line}px`);
        el.style.setProperty('padding', `${top}px 0 ${Math.max(height - top - line, 0)}px ${x}px`);
        this._paddedFor = [width, height];
    }

    /** Pads the overlay anew where its size is no longer the one it was padded for. */
    _followOverlaySize(): void {
        const el = this.element;
        if (!this._anchor || (el.offsetWidth === this._paddedFor[0] && el.offsetHeight === this._paddedFor[1])) return;
        this._padToAnchor();
        this._placeServerCaret();
    }

    /**
     * Takes the focused remote text field's caret: the system action
     * `caret,<display>,<x>,<y>,<w>,<h>`, its cursor rectangle in that
     * display's server pixels, or `caret,none` once no field reports one.
     * While this page's display holds the caret, the overlay's caret covers it
     * (`_placeServerCaret`) and a click leaves it there; otherwise a click
     * places it again.
     * @param action
     */
    onCaret(action: string): void {
        const fields = action.split(',');
        const [x, y, w, h] = fields.slice(2, 6).map(Number);
        this._serverCaret = (fields.length >= 6 && fields[1] === this.displayId &&
                             [x, y, w, h].every(Number.isFinite)) ? { x, y, w, h } : null;
        this._placeServerCaret();
    }

    /**
     * Pads the overlay so its caret covers the remote caret (`onCaret`),
     * mapped from server to page pixels as the pointer echo is, its line as
     * tall as the remote one and never under `COMPOSITION_LINE_PX / 3`.
     */
    _placeServerCaret(): void {
        const caret = this._serverCaret;
        const box = caret ? this._streamBox() : null;
        if (!caret || !box || !(box.scaleX > 0) || !(box.scaleY > 0)) return;
        this._anchorComposition(box.left + caret.x / box.scaleX, box.top + (caret.y + caret.h / 2) / box.scaleY,
                                Math.max(caret.h / box.scaleY, COMPOSITION_LINE_PX / 3));
    }

    /**
     * Focuses the overlay element so the IME composes there, unless a real form field (dashboard inputs) holds focus.
     * Nor in a frame its page made inert, which is a picture there: a frame that focuses takes the keyboard from the page around it all the same.
     */
    _focusCompositionHost(): void {
        const el = this.element;
        if (!el || typeof el.focus !== 'function' || window.frameElement?.hasAttribute('inert')) return;
        const active = document.activeElement;
        if (active && active !== document.body && active !== el &&
            (active.tagName === 'INPUT' || active.tagName === 'TEXTAREA' || ('isContentEditable' in active && active.isContentEditable === true))) {
            return;
        }
        try { el.focus({ preventScroll: true }); } catch (e) { /* detached element */ }
    }

    /**
     * Releases modifiers the event reports as no longer down. A keyup the
     * browser never delivered (grabbed by the OS, an IME, or a sibling surface
     * while focus never left) leaves the modifier in `_keyDownList`, where the
     * heartbeat refreshes it forever and every later keystroke arrives
     * modified. Trusted events carry live modifier state, so whatever they
     * report up is released. Composition and `Process` events are exempt: an
     * IME does not report modifier state reliably, even when keyCode is not
     * 229, and so is synthetic mode, where a soft key holds a modifier the
     * physical keyboard's own events do not report.
     *
     * A modifier is stale only when neither the key's position nor the keysym
     * it holds is reported down, because a remap can leave the two disagreeing
     * and either one still means the key is held: an xkb Ctrl/Alt swap leaves
     * an Alt code holding Control_L, and macOS Command holds Alt_L on a Meta
     * code, or the Control_L it stands for in a chord. Asking only one of them
     * releases a modifier mid-chord, which the server then sees as the chord
     * ending. A macOS Command found up this way lost its keyup, which the keys
     * held under it follow (`_releaseLostKey`).
     */
    _releaseDesyncedModifiers(event: ModifierEvent): void {
        if (typeof event.getModifierState !== 'function' || this._isSynth) return;
        if (this.isComposing || event.isComposing || event.keyCode === 229 ||
            event.key === 'Process') return;
        if (!_altPositionHeld(event)) this._altKeysymByCode.clear();
        for (const code of Object.keys(this._keyDownList)) {
            const keysym = this._keyDownList[code];
            const byCode = MODIFIER_STATE_BY_CODE[code];
            const byKeysym = MODIFIER_STATE_BY_KEYSYM[keysym];
            if (!byCode && !byKeysym) continue;
            if (_modifierStateHeld(event, byCode) || _modifierStateHeld(event, byKeysym)) continue;
            this._releaseLostKey(code);
        }
    }

    /**
     * Releases a held key whose keyup the stream never handled, as that keyup
     * would have.
     * @param code Physical `event.code`.
     */
    _releaseLostKey(code: string): void {
        this._sendKeyEvent(this._keyDownList[code], code, false);
        const modState = MODIFIER_STATE_BY_CODE[code];
        if (browser.isMac() && modState === 'Meta') this._releaseUnderCommand();
        else if (modState && modState !== 'Shift') this._doubtChordKey();
    }

    /**
     * Releases every held key but the modifiers once macOS Command is up.
     * Blink and WebKit never deliver the keyup of a key released while Command
     * is down, so no key held under Command is known to be down any more; one
     * still held goes down again with its next autorepeat.
     */
    _releaseUnderCommand(): void {
        for (const code of Object.keys(this._keyDownList)) {
            if (MODIFIER_STATE_BY_CODE[code]) continue;
            console.log(`macOS: Force-releasing stuck key: ${code}`);
            this._sendKeyEvent(this._keyDownList[code], code, false);
        }
    }

    /**
     * Doubts the newest key once the shortcut modifiers it went down under
     * are all up. The OS or browser can swallow the keyup of a shortcut's key
     * (Alt+key on Windows and Linux, a window manager's shortcut, a menu
     * activation), which leaves the key held and the server repeating it; yet
     * a game holds a movement key across a modifier tap (crouch + W), which
     * has to stay held. A key still held keeps autorepeating, being the
     * newest, so it is let go only once its next autorepeat is overdue: past
     * the later of two intervals after the modifiers went up and an interval
     * after its first autorepeat was due, plus `KEY_REPEAT_SLACK_MS`, by the
     * session's measured timing (`_noteKeyPress`). It stays in the heartbeat
     * until then, since the server lets go of a key whose heartbeat stops and
     * presses it again only once the heartbeat is back, which a held key
     * would feel as a stutter; a key whose keyup was lost is repeated by the
     * server until then, once its server-side repeat delay has passed.
     *
     * Where that call cannot be made nothing is doubted, and the key stays
     * held until its own keyup: in gaming mode, before the session has shown
     * a key of its kind autorepeating (`WRITING_KEY_CODE`), for a key the
     * page pressed with a constructed event, and for a key another press
     * followed, whose autorepeat that press took over (`_noteKeyPress` ends
     * the doubt then too). Before the session has shown its kind
     * autorepeating, an Alt chord's key that has not autorepeated goes at once
     * instead, as in a fresh session typed through an IME: Alt+key is the
     * chord whose keyup Windows and Linux swallow, while a game holds its keys
     * across Control and Shift. On macOS and iOS, whose held letters do not
     * autorepeat, it stays held. A timer the page ran more than an interval
     * late waits one interval more for an autorepeat queued behind it.
     */
    _doubtChordKey(): void {
        const newest = this._newestKey;
        if (this.gamingMode || !newest || !newest.owners || newest.doubt !== null ||
            !(newest.code in this._keyDownList)) return;
        for (const owner of newest.owners) {
            if (owner in this._keyDownList) return;
        }
        if (!(WRITING_KEY_CODE.test(newest.code) ? this._keyRepeat.writing : this._keyRepeat.other)) {
            if (newest.repeat === null && (newest.owners.has('AltLeft') || newest.owners.has('AltRight')) && !browser.isMac()) {
                console.log(`Input: Releasing chord key ${newest.code}: its Alt is up and it never autorepeated.`);
                this._sendKeyEvent(this._keyDownList[newest.code], newest.code, false);
            }
            return;
        }
        const delay = this._keyRepeat.delay ?? KEY_REPEAT_DELAY_FALLBACK_MS;
        const interval = this._keyRepeat.interval ?? delay;
        const now = performance.now();
        const due = Math.max(now + 2 * interval, newest.down + delay + interval) + KEY_REPEAT_SLACK_MS;
        const release = (rearmed: boolean): void => {
            newest.doubt = null;
            if (this._newestKey !== newest || this.gamingMode || !(newest.code in this._keyDownList)) return;
            // A timer the page ran late can come before an autorepeat queued in time.
            if (!rearmed && performance.now() - due > interval) {
                newest.doubt = setTimeout((): void => { release(true); }, interval + KEY_REPEAT_SLACK_MS);
                return;
            }
            console.log(`Input: Releasing chord key ${newest.code}: its modifiers are up and it stopped repeating.`);
            this._sendKeyEvent(this._keyDownList[newest.code], newest.code, false);
        };
        newest.doubt = setTimeout((): void => { release(false); }, due - now);
    }

    /**
     * Ends the doubt over a key, and its standing as a chord key: it was
     * released, it autorepeated as a held key does, or another press took its
     * autorepeat over.
     * @param key
     */
    _trustChordKey(key: NewestKey): void {
        if (key.doubt !== null) clearTimeout(key.doubt);
        key.doubt = null;
        key.owners = null;
    }

    /**
     * Releases every held key, forgets the newest key with any doubt over it
     * (`_doubtChordKey`), and stops the heartbeat; the autorepeat timing
     * measured stays, being the OS's. The armed Windows AltGr timer is
     * canceled so it cannot synthesize a Control keydown after the reset,
     * while the page is hidden or detached. Where any key was held the
     * dashboard is told (`onkeysreleased`), whose soft keys show what is held.
     */
    resetKeyboard(): void {
        this._afterDeadKey = false;
        this._writingKey = null;
        this._stopKeyHeartbeat();
        clearTimeout(this._altGrTimeout);
        this._altGrArmed = false;
        const held = Object.keys(this._keyDownList);
        for (const code of held) {
            this._sendKeyEvent(this._keyDownList[code], code, false);
        }
        this._keyDownList = {};
        if (held.length > 0) this.onkeysreleased?.();
        this._altKeysymByCode.clear();
        this._suppressDeadComposition = false;
        this._suppressDeadCompositionArmedAt = 0;
        if (this._newestKey) this._trustChordKey(this._newestKey);
        this._newestKey = null;
    }

    /**
     * Releases every held key and pointer button, and a trackpad tap's pending
     * release, and ends a touchpad scroll. A press whose release goes to another tab or app (a
     * tab switched mid-press, a touch the system took for a gesture) left the remote button down:
     * every motion after it dragged, and the next press went to a button already down and did
     * nothing, until a motion over the stream stated the buttons again. A scroll's timer can be
     * throttled in a hidden page, leaving its stop pending on the session.
     */
    releaseInput(): void {
        this.resetKeyboard();
        this._resetPointerState();
        this._endFingerScroll();
    }

    /**
     * Forgets every touch and gesture in progress, a trackpad tap's pending
     * release among them, and releases the buttons they or a press held.
     */
    _resetPointerState(): void {
        this._cancelFingers();
        if (this._activeTouches) this._activeTouches.clear();
        this._activeTouchIdentifier = null;
        this._joinedDrag = null;
        this._isTwoFingerGesture = false;
        this._twoFinger = null;
        this._gestureFingers = 0;
        this._gestureLost = false;
        this._gestureTouches = 0;
        if (this._longPressTimer) {
            clearTimeout(this._longPressTimer);
            this._longPressTimer = null;
            this._longPressTouchIdentifier = null;
        }
        clearTimeout(this._trackpadReleaseTimer);
        this._trackpadReleaseTimer = null;
        if (this._trackpadTouches) this._trackpadTouches.clear();
        this._trackpadGestureMode = null;
        this._controlClickHeld = false;
        if (this.buttonMask !== 0) {
            this.buttonMask = 0;
            this._sendMouseState();
        }
        this._releasePointerAlt();
    }

    /**
     * Before a touch lands: forgets every touch still tracked that is no
     * longer on the surface (`touches` of `event`) and, where there was one,
     * the gesture and the button it held. A touch whose end went elsewhere (a
     * tab switched, an edge swipe the system took) otherwise counted as a
     * finger down from then on, every tap after it a second finger: a
     * two-finger gesture that scrolled and never clicked.
     * @param tracked The touches the handler tracks, by identifier.
     * @param event
     */
    _forgetLiftedTouches(tracked: Map<number, unknown>, event: TouchEvent): void {
        if (!tracked || !event.touches) return;
        const down = new Set(Array.from(event.touches, (t: Touch): number => t.identifier));
        const changed = new Set(Array.from(event.changedTouches || [], (t: Touch): number => t.identifier));
        for (const id of tracked.keys()) {
            if (!down.has(id) && !changed.has(id)) {
                this._resetPointerState();
                return;
            }
        }
    }

    /** Releases held input when the page is hidden: throttled heartbeats in a background tab can exceed the server's stale-key window, and a release goes to whatever the user switched to. */
    _onVisibilityChange(): void {
        if (document.visibilityState === 'hidden') {
            this.releaseInput();
        }
    }

    /**
     * Marks an event as handled by this instance.
     * @returns False when it already was.
     */
    _guac_markEvent(e: Event): boolean {
        if (e[this._EVENT_MARKER]) {
            return false;
        }
        e[this._EVENT_MARKER] = true;
        return true;
    }

    /**
     * Keydown handler, in order: the autorepeat bookkeeping
     * (`_noteKeyPress`), the dashboard hotkeys, the native-input class,
     * modifier healing (`_releaseDesyncedModifiers`), the doubt an autorepeat
     * ends (`_doubtChordKey`), CapsLock, repeat suppression, the IME path,
     * keysym resolution with the Windows AltGr and macOS remaps, and the
     * send, wrapped in any chord modifiers the server is not holding. A key
     * pressed again while held, and not as a repeat, lost its keyup, and is
     * released before it goes down again.
     *
     * Hotkeys come before the native-input class, which exempts plain typing,
     * not the chords, and run once however long the chord is held. CapsLock is
     * swallowed: case is already resolved into `event.key` (on Blink on Linux,
     * with `_capsLockCapital`), and forwarding it would toggle the server's
     * Lock modifier and invert every letter (an OS-level remap reports a
     * different key and passes through).
     *
     * With an IME active (composing, or keyCode 229) a modifier chord is a
     * shortcut the IME will not compose, resolved from the physical code.
     * Idle IME: sent momentarily, the modifier is already held server-side;
     * an armed Windows AltGr Control is disarmed without being held, since
     * the IME may swallow the keyup a held Control would depend on. Mid-
     * composition: the keypress makes the IME commit, so the whole chord is
     * held until the composition settles and applied after the text; no
     * prompt commit means the IME consumed it. The armed Control counts as an
     * intended Ctrl either way, as the Korean IME can deliver the Process
     * keydown with ctrlKey unset. Where the key also edits text (Cmd+Backspace,
     * Ctrl+K), Blink on macOS reports it once more after the commit, as itself
     * and with the same time stamp: the chord has it already.
     *
     * The Windows AltGr and macOS remaps describe physical keys, so an event
     * the page constructed -- a soft keyboard naming the modifier it wants
     * held -- keeps the modifier it named and takes none of them.
     *
     * A shortcut chord on a non-Latin layout resolves from the physical
     * position (the OS convention), since `event.key` is a localized
     * character the server layout cannot map with the modifier; ASCII keys
     * stay layout-resolved (QWERTZ Ctrl+Z is `z`). A chord `_composesText`
     * calls text goes as its character with nothing wrapped around it.
     * Outside Chromium, Ctrl/Cmd+V keeps its default action because clipboard
     * sync rides the trusted `paste` event (lib/clipboard-sync.ts); the key
     * still streams to the remote desktop.
     */
    _handleKeyDown(event: KeyboardEvent): void {
        this._typeUnwrittenKey();
        if (!event.ctrlKey) this._releaseZoomControl();
        this._noteKeyPress(event);
        if (this._escapeHatch(event)) {
            _stopEvent(event);
            return;
        }
        if (event.ctrlKey && event.shiftKey && this.shortcutsEnabled) {
            let hotkey = null;
            if (event.code === 'KeyM' && !this.gamingMode) hotkey = this.onmenuhotkey;
            // Still held once fullscreen has begun, the chord that began it is not the session's.
            else if (event.code === 'KeyF' && (document.fullscreenElement === null ||
                (event.repeat && !(event.code in this._keyDownList)))) hotkey = this.onfullscreenhotkey;
            else if (event.code === 'KeyX') hotkey = this.ongaminghotkey;
            else if (event.code === 'KeyG') hotkey = this.ongamepadhotkey;
            if (hotkey !== null && this._guac_markEvent(event)) {
                // call() keeps `this` for the method-style default (enterFullscreen).
                if (!event.repeat) {
                    const keyboard = event.altKey || (event.metaKey && browser.isMac());
                    const back = hotkey === this.onmenuhotkey && this._takeKeyboardFromFolding();
                    if (!(back && keyboard)) hotkey.call(this, keyboard);
                }
                _stopEvent(event);
                return;
            }
        }
        if (this._targetHasClass(event.target, WHITELIST_CLASS)) return;
        if (!this._guac_markEvent(event)) return;
        this._chordKeySent = false;
        this._releaseDesyncedModifiers(event);
        const keycode = KeyboardUtil.getKeyCode(event);
        // An autorepeat shows a doubted key held, even one the heal above just doubted.
        if (event.repeat && this._newestKey?.code === keycode && this._newestKey.doubt !== null) {
            this._trustChordKey(this._newestKey);
        }
        if (keycode === 'CapsLock' && KeyboardUtil.getKey(event) === 'CapsLock') {
            _stopEvent(event);
            return;
        }
        if (keycode in this._keyDownList) {
            if (event.repeat) {
                _stopEvent(event);
                return;
            }
            this._releaseLostKey(keycode);
        }
        if (this._takesDeadKeyBack(event)) {
            _stopEvent(event);
            return;
        }
        if (this.isComposing || event.isComposing || event.keyCode === 229) {
            // Blink on Linux writes a dead key's accent alone at a key that types nothing,
            // Enter for one: it takes the key, and the accent is this keydown's keypress.
            if (this._afterDeadKey && event.key === 'Process' && !browser.isWindows() &&
                !(event.ctrlKey || event.altKey || event.metaKey)) {
                this._afterDeadKey = false;
                this._writingKey = { key: 'Dead', code: keycode };
                event.stopPropagation();
                return;
            }
            const armedCtrl = this._altGrArmed;
            // A dead key composes with the key after it: macOS Option+E is the
            // acute accent's, never Alt+E, unless mac_option_as_alt is on, which
            // makes every Option chord Alt+key, whatever the layout composes.
            const optionChord = this._macOptionAsAltActive(event) && _altPositionHeld(event);
            if ((event.ctrlKey || event.altKey || event.metaKey || armedCtrl || optionChord) &&
                (event.key !== 'Dead' || optionChord) && !this._composesText(event)) {
                const chordKeysym = this._layoutKeysym(event.code) ?? KeyboardUtil.getKeysymFromCode(event.code);
                if (chordKeysym) {
                    const commandAsControl = this._commandMeansControl(event);
                    if ((this.isComposing || event.isComposing) && !optionChord) {
                        this._pendingChord = {
                            keysym: chordKeysym,
                            ctrl: event.ctrlKey || armedCtrl || commandAsControl, alt: event.altKey,
                            meta: event.metaKey && !commandAsControl, shift: event.shiftKey,
                            at: performance.now(),
                        };
                        this._composedChordKey = `${event.code} ${event.timeStamp}`;
                    } else {
                        if (commandAsControl) this._holdCommandAsControl(event.code);
                        if (optionChord) {
                            if (this.isComposing) {
                                // WebKit starts the dead-key composition and streams its
                                // accent before keydown arrives: erase it and suppress the
                                // rest of this composition.
                                this._updateCompositionText("");
                                this._suppressDeadComposition = true;
                            } else {
                                this._suppressDeadCompositionArmedAt = performance.now();
                            }
                        }
                        if (this._altGrArmed) {
                            this._altGrArmed = false;
                            clearTimeout(this._altGrTimeout);
                        }
                        const missingMods = this._missingChordModifiers({
                            ctrl: event.ctrlKey || armedCtrl,
                            alt: event.altKey || optionChord,
                            meta: event.metaKey && !this._commandIsControl(),
                            shift: event.shiftKey,
                        });
                        this._noteMomentaryChordMods(missingMods);
                        for (const m of missingMods) this.send("kd," + m);
                        this._sendMomentaryKey(chordKeysym);
                        for (const m of missingMods.reverse()) this.send("ku," + m);
                    }
                }
            }
            _stopEvent(event);
            return;
        }

        if (this._composedChordKey === `${event.code} ${event.timeStamp}`) {
            _stopEvent(event);
            return;
        }

        const code = KeyboardUtil.getKeyCode(event);
        let keysym = KeyboardUtil.getKeysym(event);
        const capital = this._capsLockCapital(event);
        if (capital !== null) keysym = capital;

        // Gecko reports a macOS Option dead key outside the IME guard (keyCode 0,
        // isComposing false) with key === 'Dead', and an Option key a layout gives
        // no character (Unicode Hex Input's non-hex keys) has none either: both
        // yield a null keysym, which mac_option_as_alt reads by position.
        if (keysym === null &&
            this._macOptionAsAltActive(event) && _altPositionHeld(event)) {
            keysym = KeyboardUtil.getKeysymFromCode(event.code);
            this._suppressDeadCompositionArmedAt = performance.now();
        }

        // A shortcut on a dead key (Ctrl+^ on a German layout) names no character.
        if (event.key === 'Dead' && keysym === null && !event.getModifierState('AltGraph') &&
            (event.ctrlKey || event.altKey || event.metaKey)) keysym = this._layoutKeysym(code);

        if (this._altGrArmed) {
            this._altGrArmed = false;
            clearTimeout(this._altGrTimeout);
            if ((code === "AltRight") && ((event.timeStamp - this._altGrCtrlTime) < 50)) {
                keysym = KeyTable.XK_ISO_Level3_Shift;
            } else {
                this._sendKeyEvent(KeyTable.XK_Control_L, "ControlLeft", true);
            }
        }

        if (this._writesByKeypress(event)) {
            this._writingKey = { key: event.key, code };
            event.stopPropagation();
            return;
        }

        if (keysym !== null && !this._composesText(event) &&
            (event.ctrlKey || event.metaKey || event.altKey ||
                (this._macOptionAsAltActive(event) && _altPositionHeld(event)))) {
            const kchar = KeyboardUtil.getKey(event);
            if (typeof kchar === 'string' && [...kchar].length === 1) {
                const cp = kchar.codePointAt(0)!;
                // On international macOS layouts Option+letter/digit can emit an ASCII symbol
                // (e.g. DE Option+L -> '@', Option+5 -> '['); recover the base physical key
                // when mac_option_as_alt turns Option into Alt.
                const macOptionRemappedAscii = this._macOptionAsAltActive(event) &&
                    _altPositionHeld(event) &&
                    (code.startsWith('Key') || code.startsWith('Digit')) &&
                    !/^[A-Za-z0-9]$/.test(kchar);
                if (cp > 0x7f || macOptionRemappedAscii) {
                    const positional = KeyboardUtil.getKeysymFromCode(event.code);
                    if (positional) keysym = positional;
                }
            }
        }

        if (code === 'Unidentified' && keysym) {
            this._sendMomentaryKey(keysym);
            _stopEvent(event);
            return;
        }

        if (this._commandMeansControl(event)) this._holdCommandAsControl(code);

        if ((browser.isMac() || browser.isIOS()) && _isPhysicalKey(event)) {
            if (Input.macOptionAsAlt && (code === 'AltLeft' || code === 'AltRight')) {
                // Normalize Blink, Gecko (AltGraph), and WebKit (Meta_L/R) Option presses
                // to Alt_L / Alt_R so both shortcut recorders and Alt chords receive Alt.
                keysym = code === 'AltLeft' ? KeyTable.XK_Alt_L : KeyTable.XK_Alt_R;
            } else {
                switch (keysym) {
                    // Command stands in for Alt only while it stands in for Control and
                    // Option is not already mapped to Alt: otherwise Command stays Super_L
                    // (and still swaps to Control_L on Cmd+key) so Cmd+Option never collides
                    // on Alt_L.
                    case KeyTable.XK_Super_L:
                        if (Input.macCmdAsCtrl && !Input.macOptionAsAlt) keysym = KeyTable.XK_Alt_L;
                        break;
                    // X11 convention maps the right Command key onto Super_L.
                    case KeyTable.XK_Super_R: keysym = KeyTable.XK_Super_L; break;
                    case KeyTable.XK_Alt_L: keysym = KeyTable.XK_Mode_switch; break;
                    case KeyTable.XK_Alt_R: keysym = KeyTable.XK_ISO_Level3_Shift; break;
                }
            }
        }

        if (MODIFIER_STATE_BY_CODE[code] === 'Alt') this._altKeysymByCode.set(code, keysym);

        if ((browser.isMac() || browser.isIOS()) && _isPhysicalKey(event) &&
            keysym === KeyTable.XK_ISO_Level3_Shift) {
            // The right Option's keyup is unreliable, so a held ISO_Level3_Shift
            // would stick; it is sent momentarily instead.
            console.log(`macOS: AltRight pressed, sending ISO_Level3_Shift momentarily`);
            this._sendMomentaryKey(KeyTable.XK_ISO_Level3_Shift);
            _stopEvent(event);
            return;
        }

        if (code in this._keyDownList) {
            keysym = this._keyDownList[code];
        }

        const jpBadKeys: (number | null)[] = [
            KeyTable.XK_Zenkaku_Hankaku, KeyTable.XK_Eisu_toggle,
            KeyTable.XK_Katakana, KeyTable.XK_Hiragana, KeyTable.XK_Romaji
        ];
        if (browser.isWindows() && jpBadKeys.includes(keysym)) {
            this._sendMomentaryKey(keysym);
            _stopEvent(event);
            return;
        }

        const allowNativePaste = !browser.isChrome() && code === 'KeyV' &&
            (event.ctrlKey || event.metaKey) && !event.altKey &&
            !this.isComposing;
        if (!allowNativePaste) _stopEvent(event);

        if ((code === "ControlLeft") && browser.isWindows() && _isPhysicalKey(event) &&
            !(code in this._keyDownList)) {
            this._altGrArmed = true;
            this._altGrCtrlTime = event.timeStamp;
            this._altGrTimeout = setTimeout((): void => {
                this._altGrArmed = false;
                this._sendKeyEvent(KeyTable.XK_Control_L, "ControlLeft", true);
            }, 100);
            return;
        }
        // WebKit and Gecko on macOS never deliver the keyup of a key let go
        // while Command is down, so such a key goes out as a tap, and each of
        // its autorepeats as another; Blink's keyup then finds nothing held.
        // Blink's composer on Linux keeps the keyup of a shortcut's key too
        // while a dead key waits.
        const keyupLost = (browser.isMac() && event.metaKey) || (this._afterDeadKey && this._isLinuxBlink() &&
            (event.ctrlKey || event.altKey || event.metaKey));
        const tap = keyupLost && _isPhysicalKey(event) && keysym !== null && !MODIFIER_STATE_BY_CODE[code];
        const macAltHeld = this._macOptionAsAltActive(event) && _altPositionHeld(event);
        // Meta is exempt while the macOS Cmd-to-Ctrl swap carries the chord.
        if (keysym !== null && !MODIFIER_STATE_BY_CODE[code] &&
            (event.ctrlKey || event.altKey || event.metaKey || macAltHeld) &&
            !this._composesText(event)) {
            const missingMods = this._missingChordModifiers({
                ctrl: event.ctrlKey,
                alt: event.altKey || macAltHeld,
                meta: event.metaKey && !this._commandIsControl(),
                shift: event.shiftKey,
            });
            if (missingMods.length > 0) {
                this._noteMomentaryChordMods(missingMods);
                for (const m of missingMods) this.send("kd," + m);
                this._sendKeyEvent(keysym, code, true);
                if (tap) this._sendKeyEvent(keysym, code, false);
                for (const m of missingMods.reverse()) this.send("ku," + m);
                return;
            }
        }
        this._sendKeyEvent(keysym, code, true);
        if (tap) this._sendKeyEvent(keysym, code, false);
    }

    /**
     * Whether a keydown leaves its text to the keypress events after it: a
     * dead key and the character key that follows it, on Windows and in Blink
     * on Linux, ChromeOS included.
     *
     * On Windows, where the two do not combine (`'` then S on a
     * US-International layout, `^` twice) the second key writes both
     * characters, which its keydown cannot say: Blink names the key's own
     * character alone, Gecko both in one `key`. Windows sends one character
     * message for each character and both engines make each a keypress, unless
     * the keydown was canceled.
     *
     * On Linux Blink's keydown names the key's own character as well (`e` for
     * the ê of `^` then E, Chrome 159), and the keypress the one they make. Two
     * that do not combine arrive as a text input (`_handleTextInput`). ChromeOS
     * reports the same (`'` then E on its US International layout, Chrome 158),
     * except that a key writing nothing after a dead key, Enter among them, is
     * a keydown `Process` that writes nothing, and Enter's keyup never comes.
     *
     * A named key between the two (Shift, an arrow) leaves the wait standing,
     * and a key that writes one character after all is typed all the same; on
     * Linux a shortcut leaves it too, and any named key but a modifier ends it. A
     * shortcut chord is no text, nor is a keydown the page dispatched, which
     * no keypress follows.
     * @param event
     * @returns
     */
    _writesByKeypress(event: KeyboardEvent): boolean {
        const linux = this._isLinuxBlink();
        if (!(browser.isWindows() || linux) || event.isTrusted === false) return false;
        const chord = !event.getModifierState('AltGraph') && (event.ctrlKey || event.altKey || event.metaKey);
        if (linux && chord) return false;
        const dead = event.key === 'Dead';
        if (!dead && /^[A-Z][A-Za-z0-9]+$/.test(event.key)) {
            if (linux && !MODIFIER_STATE_BY_CODE[event.code]) this._afterDeadKey = false;
            return false;
        }
        const writes = dead || this._afterDeadKey;
        this._afterDeadKey = dead;
        return writes && !chord;
    }

    /**
     * The keysym of the ASCII character a key of the client's layout writes
     * unshifted, for a shortcut whose keydown does not name it, in Blink on a
     * Linux desktop. A layout changed since shows at the next call.
     * @param code
     * @returns The keysym, or null where the layout map has none.
     */
    _layoutKeysym(code: string): number | null {
        if (!this._isLinuxBlink()) return null;
        const written = this._layoutKeys?.get(code);
        this._readLayoutKeys();
        return written !== undefined && /^[!-~]$/.test(written) ? Keysyms.lookup(written.charCodeAt(0)) : null;
    }

    /** Reads the client's layout for `_layoutKeysym`. */
    _readLayoutKeys(): void {
        void readLayoutKeys().then((keys: ReadonlyMap<string, string> | null): void => { this._layoutKeys = keys; });
    }

    /**
     * Whether a BackSpace only takes back the dead key pressed just before it,
     * for which nothing was sent: sent, it would delete the character in front.
     * That is Blink's own composer on Linux, at work where no editable field
     * has the focus (`keysOnly`); it reports the keydown, and on X11 never the
     * keyup. In an editable field the toolkit's composer keeps such a BackSpace
     * to itself, and one that arrives is for the text.
     * @param event
     * @returns
     */
    _takesDeadKeyBack(event: KeyboardEvent): boolean {
        if (!this._afterDeadKey || event.key !== 'Backspace' || !this._isLinuxBlink() ||
            (isTag(event.target, 'input') && !event.target.readOnly) ||
            event.ctrlKey || event.altKey || event.metaKey) return false;
        this._afterDeadKey = false;
        return true;
    }

    /**
     * Keypress handler: types the character where the keydown left it to this
     * event (`_writesByKeypress`). The key's own character, the last its keydown
     * names, is held until its keyup as any key is; the dead key's is a tap.
     */
    _handleKeyPress(event: KeyboardEvent): void {
        const writing = this._writingKey;
        if (writing === null || !this._guac_markEvent(event)) return;
        _stopEvent(event);
        writing.wrote = true;
        if (!_isCharacterKey(event.key)) return;
        const { key, code } = writing;
        const own = key !== 'Dead' && code !== 'Unidentified' && [...key].at(-1) === event.key;
        const keysym = own ? Keysyms.lookup(event.key.codePointAt(0)!) : null;
        if (!keysym) {
            this._typeText(event.key);
            return;
        }
        // The key wrote its character twice.
        this._sendKeyEvent(keysym, code, false);
        this._sendKeyEvent(keysym, code, true);
    }

    /**
     * Types the character of a key that was left to its keypress (`_writesByKeypress`)
     * where none came by the next key event: Blink writes nothing on Wayland, in a
     * read-only field, for a dead key and a letter it does not combine with.
     */
    _typeUnwrittenKey(): void {
        const writing = this._writingKey;
        this._writingKey = null;
        if (writing && !writing.wrote && !this.isComposing && _isCharacterKey(writing.key)) this._typeText(writing.key);
    }

    /** Keyup handler: releases the keysym the key went down with, with the macOS Command and Windows Shift cleanups. */
    /**
     * Leaves gaming mode on three quick Escape presses in a row, for
     * environments where the browser's held-Escape exit never fires. The
     * third press is swallowed.
     * @param event
     * @returns True when the press ended gaming mode.
     */
    _escapeHatch(event: KeyboardEvent): boolean {
        if (!this.gamingMode || event.repeat) return false;
        const now = performance.now();
        if (event.code !== 'Escape' || now - this._lastEscapeAt > 1000) {
            this._escapePresses = 0;
        }
        this._lastEscapeAt = now;
        if (event.code !== 'Escape') return false;
        this._escapePresses += 1;
        if (this._escapePresses < 3) return false;
        this._escapePresses = 0;
        this.toggleGamingMode();
        return true;
    }

    _handleKeyUp(event: KeyboardEvent): void {
        if (this._targetHasClass(event.target, WHITELIST_CLASS)) {
            // Focus moved to a native control while the stream held the key.
            const code = KeyboardUtil.getKeyCode(event);
            if (code in this._keyDownList) this._releaseLostKey(code);
            this._releaseCommandControl(event);
            return;
        }
        if (!this._guac_markEvent(event)) return;
        
        _stopEvent(event);

        const code = KeyboardUtil.getKeyCode(event);
        if (code === this._writingKey?.code) this._typeUnwrittenKey();
        // Blink on Linux keeps to itself the keyup of a Shift let go while a
        // dead key's composition is open, and the letter's shows it up.
        if (this._isLinuxBlink() && event.isTrusted && !MODIFIER_STATE_BY_CODE[code]) this._releaseDesyncedModifiers(event);

        if (code === 'CapsLock' && KeyboardUtil.getKey(event) === 'CapsLock') {
            // Never forwarded on keydown, so nothing to release.
            return;
        }

        if (browser.isMac() && (code === 'MetaLeft' || code === 'MetaRight')) {
            console.log(`macOS: Command key ('${code}') released. Cleaning up potentially stuck keys.`);
            this._releaseUnderCommand();
        }

        // Abort the armed AltGr sequence: this key-up is not AltRight.
        if (this._altGrArmed) {
            this._altGrArmed = false;
            clearTimeout(this._altGrTimeout);
            this._sendKeyEvent(KeyTable.XK_Control_L, "ControlLeft", true);
        }

        this._altKeysymByCode.delete(code);
        if (event.key === 'Dead') this._suppressDeadCompositionArmedAt = 0;
        const keysym = this._keyDownList[code];
        this._sendKeyEvent(keysym, code, false);
        if (POINTER_ALT_CODE in this._keyDownList &&
            !(typeof event.getModifierState === 'function' ? event.getModifierState('Alt') : event.altKey)) {
            this._releasePointerAlt();
        }
        this._releaseCommandControl(event);
        const modState = MODIFIER_STATE_BY_CODE[code];
        if (modState && modState !== 'Shift') this._doubtChordKey();

        if (browser.isWindows() && ((code === 'ShiftLeft') || (code === 'ShiftRight'))) {
            if ('ShiftRight' in this._keyDownList) {
                this._sendKeyEvent(this._keyDownList['ShiftRight'], 'ShiftRight', false);
            }
            if ('ShiftLeft' in this._keyDownList) {
                this._sendKeyEvent(this._keyDownList['ShiftLeft'], 'ShiftLeft', false);
            }
        }
    }

    /**
     * Streams a preedit change as backspaces and momentary presses, diffed
     * per codepoint rather than UTF-16 unit: an astral character is one keysym
     * and one backspace on the server, and its surrogate halves are not
     * keysyms. Under `preeditOnPage` it is shown on the page instead and
     * nothing is sent.
     * @param newText The preedit as it stands; empty takes it back.
     */
    _updateCompositionText(newText: string): void {
        // Blink on Wayland starts a composition for a shortcut on a dead key,
        // whose accent would go out as a second shortcut.
        if (this.compositionString === "" && this._isLinuxBlink() &&
            Object.values(this._keyDownList).some(_isChordModifierKeysym)) return;
        if (Input.preeditOnPage) {
            this.compositionString = newText || "";
            this._showCompositionBox(this.compositionString);
            return;
        }
        this.compositionString = this._streamTextDiff(this.compositionString, newText || "", true);
    }

    /**
     * Sends a composition's commit where the preedit stood: diffed against
     * the streamed preedit, or, with the preedit on the page, whole, as the
     * session holds none of it.
     * @param text The commit.
     */
    _commitCompositionText(text: string): void {
        if (!Input.preeditOnPage) {
            this._updateCompositionText(text);
            return;
        }
        this._updateCompositionText("");
        this._streamTextDiff("", text, true);
    }

    /**
     * Shows a preedit in a box over the stream, at the overlay's caret, where
     * the input method's candidates open too (`_anchorComposition`): the
     * caret the session reports, else the last click. Many programs report
     * their caret one key late, terminals and GTK's among them, so beside a
     * reported caret the box starts a little to its right and covers none of
     * the text before it. It takes no pointer events and is hidden from
     * assistive technology, which reads the input method's own window.
     * @param text The preedit; empty removes the box.
     */
    _showCompositionBox(text: string): void {
        let box = this._compositionBox;
        if (!text) {
            if (box) box.remove();
            this._compositionBox = null;
            return;
        }
        const el = this.element;
        if (!el || typeof el.getBoundingClientRect !== 'function') return;
        if (!box) {
            box = this._compositionBox = document.createElement('div');
            box.className = 'selkies-ime-preedit';
            box.setAttribute('aria-hidden', 'true');
            box.style.cssText = 'position: fixed; z-index: 2147483647; pointer-events: none; box-sizing: border-box; ' +
                'padding: 0 4px; border-radius: 3px; white-space: pre; overflow: hidden; text-decoration: underline; ' +
                'font-family: sans-serif; background-color: #fff; color: #000; box-shadow: 0 0 0 1px rgba(0, 0, 0, 0.4);';
            document.body.appendChild(box);
        }
        box.textContent = text;
        const rect = el.getBoundingClientRect();
        const scale = rect.width / (el.offsetWidth || rect.width || 1) || 1;
        const px = (value: string): number => (Number.parseFloat(value) || 0) * scale;
        const line = px(el.style.lineHeight) || COMPOSITION_LINE_PX;
        const font = Math.min(Math.max(line * 2 / 3, COMPOSITION_FONT_PX[0]), COMPOSITION_FONT_PX[1]);
        box.style.maxWidth = `${rect.width}px`;
        box.style.lineHeight = `${font * 1.4}px`;
        box.style.fontSize = `${font}px`;
        const gap = this._serverCaret ? line * 0.45 : 0;
        const left = Math.min(rect.left + px(el.style.paddingLeft) + gap, rect.right - box.offsetWidth);
        const top = Math.min(rect.top + px(el.style.paddingTop) + (line - box.offsetHeight) / 2, rect.bottom - box.offsetHeight);
        box.style.left = `${Math.max(left, rect.left)}px`;
        box.style.top = `${Math.max(top, rect.top)}px`;
    }

    /**
     * Sends the backspaces and presses, per codepoint, that turn `oldText` into `newText`; with `asCommit`, the
     * typed run may go as one text commit (`_sendAsCommit`).
     * @param oldText
     * @param newText
     * @param [asCommit]
     * @returns `newText`, to keep as the typed state.
     */
    _streamTextDiff(oldText: string, newText: string, asCommit: boolean = false): string {
        this._releaseZoomControl();
        const oldChars = Array.from(oldText);
        const newChars = Array.from(newText);
        let diff_start = 0;
        while (diff_start < oldChars.length && diff_start < newChars.length && oldChars[diff_start] === newChars[diff_start]) {
            diff_start++;
        }

        const backspaces = oldChars.length - diff_start;
        for (let i = 0; i < backspaces; i++) {
            this._sendMomentaryKey(KeyTable.XK_BackSpace);
        }

        const typed: [string, number][] = [];
        for (let i = diff_start; i < newChars.length; i++) {
            const keysym = Keysyms.lookup(newChars[i].codePointAt(0)!);
            if (keysym) typed.push([newChars[i], keysym as number]);
        }
        if (!asCommit || !this._sendAsCommit(typed)) {
            for (const [, keysym] of typed) this._sendMomentaryKey(keysym);
        }
        return newText;
    }

    /**
     * Sends an IME commit of two or more characters past Latin-1 (CJK) as one text commit, which the server types
     * after binding its new characters in one keymap change, where a press each would cost each its own change.
     * @param typed  The commit's characters with their keysyms.
     * @returns Whether it went as a text commit.
     */
    _sendAsCommit(typed: ([string, number])[]): boolean {
        if (typed.length < 2 || !typed.some(([, keysym]: [string, number]): boolean => keysym >= 0x01000000) || this._chordModifierHeld()) {
            return false;
        }
        this.send("co,end," + typed.map(([ch]: [string, number]): string => ch).join(""));
        return true;
    }

    /**
     * Composition start. The textInput echo stamp is cleared, since a commit
     * of this composition that matches it is real typing, and so is a chord
     * held from a composition that continued instead of committing, which the
     * IME consumed itself.
     */
    _compositionStart(event: CompositionEvent): void {
        if (!this._guac_markEvent(event)) return;
        this.isComposing = true;
        this.compositionString = "";
        this._showCompositionBox("");
        this._lastTextInputCommit = null;
        this._pendingChord = null;
        if (this._optionHeldAsAlt() || (this._suppressDeadCompositionArmedAt > 0 &&
            (performance.now() - this._suppressDeadCompositionArmedAt) < 150)) {
            this._suppressDeadComposition = true;
            this._suppressDeadCompositionArmedAt = 0;
        } else {
            this._suppressDeadComposition = false;
            this._suppressDeadCompositionArmedAt = 0;
        }
    }

    /**
     * Fires the chord held during composition once the commit's text has
     * been delivered. Scheduled with `setTimeout(0)` from `_compositionEnd` so
     * the browser's post-commit input event (which carries the committed text
     * on Linux) is processed first; a stale chord (no prompt commit) is
     * dropped. Sent as a self-contained press and release sequence: the
     * chord's modifier keydowns were swallowed by the composition guard, so
     * nothing is held server-side, and a modifier held across the commit
     * would turn the preedit clear into Ctrl+BackSpace.
     */
    _flushPendingChord(): void {
        const chord = this._pendingChord;
        this._pendingChord = null;
        if (chord === null) return;
        if (performance.now() - chord.at > 500) return;
        this._releaseZoomControl();
        const mods = [];
        if (chord.ctrl) mods.push(KeyTable.XK_Control_L);
        if (chord.alt) mods.push(KeyTable.XK_Alt_L);
        if (chord.meta) mods.push(KeyTable.XK_Super_L);
        if (chord.shift) mods.push(KeyTable.XK_Shift_L);
        this._noteMomentaryChordMods(mods);
        for (const m of mods) this.send("kd," + m);
        this.send("kd," + chord.keysym);
        this.send("ku," + chord.keysym);
        for (const m of mods.reverse()) this.send("ku," + m);
    }

    /** Composition update: streams the preedit diff. */
    _compositionUpdate(event: CompositionEvent): void {
        if (!this._guac_markEvent(event)) return;
        if (!this.isComposing) return;
        if (this._suppressDeadComposition) return;
        this._updateCompositionText(event.data);
    }

    /**
     * Composition end. An empty-data end means the commit rides the following
     * textInput, so it only clears the preedit; a non-empty end is the commit,
     * except the one Blink chains after its own textInput. On Linux the input
     * methods deliver the syllable on the textInput after the end, so the end
     * is clear-only wherever the engine has that event.
     */
    _compositionEnd(event: CompositionEvent): void {
        if (!this._guac_markEvent(event)) return;
        if (!this.isComposing) return;
        if (this._suppressDeadComposition) {
            this._suppressDeadComposition = false;
            this._suppressDeadCompositionArmedAt = 0;
            this.isComposing = false;
            this.compositionString = "";
            this._clearCompositionHostSoon();
            return;
        }
        if (this._pendingChord !== null) {
            setTimeout((): void => this._flushPendingChord(), 0);
        }
        const echo = this._lastTextInputCommit;
        const echoMatches = echo !== null && echo.data === event.data &&
            (performance.now() - echo.at) < 400;
        if ((browser.isLinux() && browser.hasTextInput()) || !event.data || echoMatches) {
            this._updateCompositionText("");
            this.isComposing = false;
            this.compositionString = "";
            this._clearCompositionHostSoon();
            return;
        }
        this._commitCompositionText(event.data);
        this.isComposing = false;
        this.compositionString = "";
        this._clearCompositionHostSoon();
    }

    /**
     * Empties the overlay input once the IME is idle: committed text would
     * accumulate there, and some IMEs reconvert against that stale surrounding
     * text and corrupt later syllables. Never synchronously mid-composition,
     * since mutating the value then aborts the active composition. The
     * overlay's caret then moves to where the remote caret went meanwhile.
     */
    _clearCompositionHostSoon(): void {
        setTimeout((): void => {
            if (this.isComposing) return;
            const el = this.element;
            if (isTag(el, 'input') && el.value) {
                el.value = '';
            }
            this._resetAssist();
            this._placeServerCaret();
        }, 0);
    }

    /** Empties the assist field and forgets what was typed from it. */
    _resetAssist(): void {
        const assist = this.keyboardInputAssist;
        if (assist && assist.value) assist.value = '';
        this._assistTyped = "";
    }

    /** Composition start in the assist field: only the state is raised, since the field's input events carry the preedit. */
    _assistCompositionStart(event: CompositionEvent): void {
        if (!this._guac_markEvent(event)) return;
        this.isComposing = true;
        this._assistComposing = true;
        this._lastTextInputCommit = null;
        this._pendingChord = null;
    }

    /** Composition end in the assist field: the wire is brought level with the field (a cancel erases), then the field is emptied. */
    _assistCompositionEnd(event: CompositionEvent): void {
        if (!this._guac_markEvent(event)) return;
        if (!this._assistComposing) return;
        if (this._pendingChord !== null) {
            setTimeout((): void => this._flushPendingChord(), 0);
        }
        this.isComposing = false;
        this._assistComposing = false;
        this._assistTyped = this._streamTextDiff(this._assistTyped, (isTag(event.target, 'input') ? event.target.value : "") || "");
        this._clearCompositionHostSoon();
    }

    /** Focus change on the assist field: the dashboards empty it without an input event, and a blur abandons a composition without an end. */
    _assistFocusChange(): void {
        if (this._assistComposing) {
            this._assistComposing = false;
            this.isComposing = false;
        }
        this._assistTyped = "";
    }

    /**
     * Types a string as momentary presses, one keysym per codepoint so an
     * astral character is sent whole rather than as two lone surrogates the
     * server cannot type. Each character carries its own keysym and the server
     * resolves the shift level; injecting Shift around the unshifted keysym
     * would lose the case wherever the X keymap does not bind Shift as a real
     * modifier. Sent as raw presses rather than through `_sendKeyEvent` to
     * skip per-character heartbeat churn.
     * @param text
     */
    _typeText(text: string): void {
        this._releaseZoomControl();
        const typed: [string, number][] = [];
        for (const char of text) {
            const keysym = Keysyms.lookup(char.codePointAt(0)!);
            if (keysym) typed.push([char, keysym as number]);
        }
        if (this._sendAsCommit(typed)) return;
        for (const [, keysym] of typed) {
            this.send("kd," + keysym);
            this.send("ku," + keysym);
        }
    }

    /**
     * Types a textInput commit, unless it is the echo of a chord the keydown
     * path already sent (`_chordEchoPending`), and stamps it so the
     * compositionend Blink chains after it only clears the preedit. Only an
     * IME commit reaches this: plain keydowns are stopped before the browser
     * action, and Blink can deliver a commit as textInput with an empty
     * compositionend. The preedit still on the server is erased first, the
     * commit landing where it stood: WebKit commits a dead key's letter with
     * no update before it, so erasing after would take the letter and leave
     * the accent. A commit the composition's last update already streamed is
     * the preedit as it stands, and is left there rather than typed twice;
     * with the preedit on the page nothing was streamed, so it is typed.
     */
    _handleTextInput(event: InputEvent): void {
        if (!event.data) return;
        if (this._suppressDeadComposition) {
            this._clearCompositionHostSoon();
            return;
        }
        if (this._chordEchoPending()) return;
        if (this.isComposing && this.compositionString === event.data && !Input.preeditOnPage) {
            // Blink's last update carried the commit, so the server holds it already.
            this.compositionString = "";
        } else {
            if (this.isComposing) this._updateCompositionText("");
            this._typeText(event.data);
        }
        this._lastTextInputCommit = { data: event.data, at: performance.now() };
        this._clearCompositionHostSoon();
    }

    /** True while a chord modifier is held server-side or momentarily pressed. */
    _chordModifierHeld(): boolean {
        if (this._momentaryChordMods.size > 0) return true;
        for (const code in this._keyDownList) {
            if (_isChordModifierKeysym(this._keyDownList[code])) return true;
        }
        return false;
    }

    /**
     * Whether the text event being handled is the browser's echo of a chord
     * the keydown path already sent, which must not also type the letter.
     * Consumed once answered.
     *
     * A held chord modifier alone does not decide it, because the keydown
     * path sends a key only when it can name one: a soft keyboard on Android
     * Chromium reports a tap as keyCode 229 with no key or code, and the
     * letter arrives only as the assist input's text, which has to go out as
     * the plain key the held modifier turns into the shortcut (iOS names the
     * key on the keydown and takes the momentary path, so it never depended
     * on this). A keydown that sent nothing therefore leaves the text to be
     * typed.
     * @returns
     */
    _chordEchoPending(): boolean {
        if (!this._chordModifierHeld() || !this._chordKeySent) return false;
        this._chordKeySent = false;
        return true;
    }

    /**
     * Chord modifiers the event reports held but which are absent from
     * `_keyDownList` (their keydowns were swallowed by an IME or OS grab, or an
     * earlier heal released them); these must be re-pressed around the chord
     * key or it lands as a bare keypress and types the letter.
     * @returns Keysyms to press, in order.
     */
    _missingChordModifiers({ ctrl, alt, meta, shift }: { ctrl: boolean; alt: boolean; meta: boolean; shift: boolean }): number[] {
        const missing = [];
        if (ctrl && !this._keysymHeld(KeyTable.XK_Control_L, KeyTable.XK_Control_R)) {
            missing.push(KeyTable.XK_Control_L);
        }
        if (alt && !this._keysymHeld(KeyTable.XK_Alt_L, KeyTable.XK_Alt_R)) {
            missing.push(KeyTable.XK_Alt_L);
        }
        if (meta && !this._keysymHeld(KeyTable.XK_Super_L, KeyTable.XK_Super_R,
                                      KeyTable.XK_Meta_L, KeyTable.XK_Meta_R)) {
            missing.push(KeyTable.XK_Super_L);
        }
        if (shift && !this._keysymHeld(KeyTable.XK_Shift_L, KeyTable.XK_Shift_R)) {
            missing.push(KeyTable.XK_Shift_L);
        }
        return missing;
    }

    /** Registers momentary chord modifiers for `_chordModifierHeld`, briefly. */
    _noteMomentaryChordMods(keysyms: number[]): void {
        for (const ks of keysyms) this._momentaryChordMods.add(ks);
        clearTimeout(this._momentaryChordModsTimer);
        this._momentaryChordModsTimer = setTimeout((): void => this._momentaryChordMods.clear(), 250);
    }

    /**
     * Whether the chord picked the character in `key` rather than naming a
     * shortcut, so that character is the payload and no modifier is wrapped
     * around it.
     *
     * A layout picks characters with Shift and the level-3 shift; Control and
     * Command sit under no glyph, so a chord holding either is a shortcut.
     * That leaves the Alt-position key, which the engines cannot settle:
     * `AltGraph` separates a level-3 shift from a plain Alt only where the
     * engine reports it, which Gecko does for macOS Option and Blink does
     * not. The answer comes instead from what this client resolved that key
     * to when it went down (`_altShiftsLevel`), which is what the server is
     * holding for it.
     *
     * The Control and Command flags stand in for a keydown that never arrived
     * (an IME or an OS grab swallowed it), but not alongside `AltGraph`: an
     * engine with no AltGraph flag of its own reports AltGr as the Ctrl+Alt
     * pair it sits on, and that Ctrl is the same key, not a second one.
     * @param event
     * @returns
     */
    _composesText(event: KeyboardEvent): boolean {
        if (!_isCharacterKey(KeyboardUtil.getKey(event))) return false;
        for (const code of SHORTCUT_MODIFIER_CODES) {
            if (code in this._keyDownList) return false;
        }
        if ((event.ctrlKey || event.metaKey) &&
            !(typeof event.getModifierState === 'function' &&
              event.getModifierState('AltGraph'))) {
            return false;
        }
        return _altPositionHeld(event) && this._altShiftsLevel(event);
    }

    /**
     * Whether an Option key is down as Alt under `mac_option_as_alt`: then no
     * composition is the user's text, including one macOS chains after the
     * dead accent it commits when another Option key follows.
     * @returns
     */
    _optionHeldAsAlt(): boolean {
        return (browser.isMac() || browser.isIOS()) && Input.macOptionAsAlt &&
            ('AltLeft' in this._keyDownList || 'AltRight' in this._keyDownList);
    }

    /** Whether the current physical keyboard event runs with macOS Option mapped to Alt. */
    _macOptionAsAltActive(event: KeyboardEvent): boolean {
        return (browser.isMac() || browser.isIOS()) && Input.macOptionAsAlt && _isPhysicalKey(event);
    }

    /**
     * Whether at least one Alt-position key is recorded in `_altKeysymByCode`
     * and none of them resolves to `Alt_L` or `Alt_R` (returns `false` when
     * `_altKeysymByCode` is empty).
     */
    _altKeysymShiftsLevel(): boolean {
        for (const keysym of this._altKeysymByCode.values()) {
            if (keysym === KeyTable.XK_Alt_L || keysym === KeyTable.XK_Alt_R) return false;
        }
        return this._altKeysymByCode.size > 0;
    }

    /**
     * Whether every Alt-position key down is a level shift rather than Alt.
     * This client wraps Alt_L around a chord because it read the Alt-position
     * key as Alt, so a key it read as anything else must not be wrapped: the
     * `getKeysym` remaps put macOS Option on Mode_switch, ISO_Level3_Shift, or
     * Meta_L there, and only Alt_L/Alt_R name the action modifier. With
     * nothing resolved for it -- a keydown an IME or an OS grab swallowed --
     * only an engine's own `AltGraph` says it shifted a level, unless
     * `mac_option_as_alt` explicitly maps Option to Alt.
     * @param event
     * @returns
     */
    _altShiftsLevel(event: KeyboardEvent): boolean {
        if (this._macOptionAsAltActive(event)) return false;
        if (this._altKeysymByCode.size === 0) {
            return typeof event.getModifierState === 'function' &&
                event.getModifierState('AltGraph');
        }
        return this._altKeysymShiftsLevel();
    }

    /**
     * True when a key the user holds holds one of the keysyms: the Control the
     * page pressed for a pinch (`_sendZoomNotches`) is no key, so a Ctrl+wheel
     * under it is the same pinch going on.
     */
    _userHoldsKeysym(...keysyms: number[]): boolean {
        for (const code in this._keyDownList) {
            if (code !== ZOOM_CONTROL_CODE && keysyms.includes(this._keyDownList[code])) return true;
        }
        return false;
    }

    /** True when any of the given keysyms is currently held server-side. */
    _keysymHeld(...keysyms: number[]): boolean {
        for (const code in this._keyDownList) {
            if (keysyms.includes(this._keyDownList[code])) return true;
        }
        return false;
    }

    /**
     * Whether an event is a macOS Command chord that names the Control one
     * (`mac_cmd_as_ctrl`): Command alone, or with Shift, over another key.
     * @param event
     * @returns
     */
    _commandMeansControl(event: KeyboardEvent): boolean {
        const code = KeyboardUtil.getKeyCode(event);
        return browser.isMac() && Input.macCmdAsCtrl && _isPhysicalKey(event) && code !== "MetaLeft" &&
            code !== "MetaRight" && event.metaKey && !event.ctrlKey && !event.altKey;
    }

    /**
     * Holds Control for the Command key that is down, in place of what
     * Command was sent as. It is held on Command's code, whose state
     * `_releaseDesyncedModifiers` reads for it. A Command that went down before
     * the page had the keyboard (held through Cmd+Tab back to it), or while an
     * input method composed, is taken for the left one: the keyup after which no
     * Command is down (`_releaseCommandControl`), or the next event showing it
     * up, releases it.
     * @param code The key pressed under Command.
     */
    _holdCommandAsControl(code: string): void {
        if (this._commandIsControl()) return;
        const command = !this._keyDownList["MetaLeft"] && this._keyDownList["MetaRight"] ? "MetaRight" : "MetaLeft";
        for (const held of ["MetaLeft", "MetaRight"]) {
            if (!this._keyDownList[held]) continue;
            console.log(`macOS: Cmd+key detected for code '${code}'. Remapping Cmd to Ctrl.`);
            this._sendKeyEvent(this._keyDownList[held], held, false);
        }
        this._sendKeyEvent(KeyTable.XK_Control_L, command, true);
    }

    /**
     * Releases the Control a macOS Command stands for once the keyup of either
     * Command says none is down: the page may hold it on the other one's code
     * (`_holdCommandAsControl`).
     * @param event A keyup.
     */
    _releaseCommandControl(event: KeyboardEvent): void {
        const code = KeyboardUtil.getKeyCode(event);
        if (!browser.isMac() || (code !== 'MetaLeft' && code !== 'MetaRight') || event.metaKey || !_isPhysicalKey(event)) return;
        for (const held of ['MetaLeft', 'MetaRight']) {
            if (this._keyDownList[held] === KeyTable.XK_Control_L) this._sendKeyEvent(KeyTable.XK_Control_L, held, false);
        }
    }

    /** True while a macOS Command key holds the Control a chord made it stand for. */
    _commandIsControl(): boolean {
        return this._keyDownList["MetaLeft"] === KeyTable.XK_Control_L ||
            this._keyDownList["MetaRight"] === KeyTable.XK_Control_L;
    }

    /**
     * Mirrors the assist field onto the server: each input event sends the
     * diff from the value as last typed, and the field is emptied once
     * nothing composes in it. The value is the source because the engines
     * differ in what an event carries: Android commits plain text, iOS keeps
     * the Pinyin preedit in the field and replaces it with the candidate.
     * Emptying the field mid-composition aborts the composition, which
     * then restarts on every key and re-sends the whole preedit. WebKit
     * confirms by emptying and refilling the field in two events, so an
     * empty field mid-composition waits for the next event: the refill is
     * then a no-op, and a composition end erases what a cancel left. Where
     * only keys count (`keysOnly`), a preedit past the Latin letters is sent
     * once it is finished: the session may have no key for it, and the
     * backspaces that correct it would erase what stood before.
     */
    _handleMobileInput(event: InputEvent): void {
        const field = event.target;
        if (!isTag(field, 'input')) return;
        if (this._chordEchoPending()) {
            this._resetAssist();
            return;
        }
        const value = field.value || "";
        if (this.isComposing && (!value || (Input.keysOnly && /[^\0-\u024f]/.test(value)))) return;
        this._assistTyped = this._streamTextDiff(this._assistTyped, value);
        if (!this.isComposing) this._resetAssist();
    }

    /**
     * The button a press or release is of. Gecko on macOS reports a
     * Control-click as the secondary button while `buttons` holds the primary
     * alone, where Blink and WebKit report the primary; taken as reported, the
     * press would add a secondary to the primary the motion before it stated
     * and the release would leave that primary held. The press is read from
     * `buttons` there and its release follows it, so every engine sends
     * Control and the primary button. Under `macCtrlClickAsRightClick` an
     * Apple device's Control-click is the secondary button instead
     * (`_takesControlClick`).
     * @param event
     * @param down 1 for a press, 0 for a release.
     * @returns The button, as `MouseEvent.button` counts.
     */
    _pressedButton(event: MouseEvent, down: number): number {
        if (this._takesControlClick(event, down)) return 2;
        if (event.button !== 2) return event.button;
        if (down) this._primaryAsSecondary = event.ctrlKey && (event.buttons & 0x3) === 0x1;
        if (!this._primaryAsSecondary) return 2;
        if (!down) this._primaryAsSecondary = false;
        return 0;
    }

    /**
     * Whether a press or release is of a macOS Control-click sent as the
     * secondary button, as macOS itself makes it, under
     * `macCtrlClickAsRightClick` on an Apple device. The Control the session
     * holds is released before the press goes out, since an application takes
     * a secondary click with Control held for a chord of its own. It stays
     * released until the key goes down again, as one the page never saw
     * would: a key chord or a wheel turn made while it is still down adds it
     * for itself (`_missingChordModifiers`, `_mouseWheelWrapper`). The release
     * that ends the press is the secondary button's too, whichever button the
     * engine names, and motion in between carries it (`_controlClickButtons`).
     * @param event
     * @param down 1 for a press, 0 for a release.
     * @returns
     */
    _takesControlClick(event: MouseEvent, down: number): boolean {
        if (event.button !== 0 && event.button !== 2) return false;
        if (!down) {
            const held = this._controlClickHeld;
            this._controlClickHeld = false;
            return held;
        }
        this._controlClickHeld = Input.macCtrlClickAsRightClick && browser.isMac() && _isMacControlClick(event);
        if (this._controlClickHeld) this._releaseControl();
        return this._controlClickHeld;
    }

    /** Releases every key the session holds as Control, by the keysym it went down with. */
    _releaseControl(): void {
        for (const code of Object.keys(this._keyDownList)) {
            const keysym = this._keyDownList[code];
            if (MODIFIER_STATE_BY_KEYSYM[keysym] === 'Control') this._sendKeyEvent(keysym, code, false);
        }
    }

    /** Whether synthetic PointerAlt is currently recorded in `_keyDownList`. */
    _pointerAltHeld(): boolean {
        return Boolean(this._keyDownList && POINTER_ALT_CODE in this._keyDownList);
    }

    /** Releases the synthetic Alt held for an unfocused pointer press or drag. */
    _releasePointerAlt(): void {
        if (this._pointerAltHeld()) {
            this._sendKeyEvent(KeyTable.XK_Alt_L, POINTER_ALT_CODE, false);
        }
    }

    /**
     * The buttons motion over the stream reports, with the primary of a held
     * Control-click carried as the secondary button it went out as
     * (`_takesControlClick`): the hand still holds the primary, and a drag
     * stating it would add a second button to the press. Motion with the
     * primary up ends the press, so one whose release went elsewhere does not
     * turn a later drag into a secondary one.
     * @param buttons Held buttons, in the wire's numbering.
     * @returns
     */
    _controlClickButtons(buttons: number): number {
        if (!this._controlClickHeld) return buttons;
        if ((buttons & 0x1) === 0) {
            this._controlClickHeld = false;
            return buttons;
        }
        return (buttons & ~0x1) | 0x4;
    }

    /**
     * Mouse and pen handler: moves the page-drawn cursor (to the predicted
     * position where the engine offers one), maps the position through the
     * sink or the window math, keeps the button mask, and sends motion
     * through `_queueCoalescedMouseMove`, button events flushing what is
     * pending first. Button events map their own coordinates too: a
     * non-hovering stylus emits no pointermove before contact, and a press
     * right after a pointer lock ends has only seen deltas. Under pointer
     * lock the payload is the movement delta instead, in CSS pixels, scaled
     * and quantized where the motion is sent so what is sent at once rounds
     * once. Where the engine delivers motion as `pointerrawupdate`
     * (`_handleRawPointerUpdate`), that sends it, and the frame-aligned
     * `mousemove` or pen `pointermove` reporting the same motion only moves
     * the page-drawn cursor.
     * Ctrl+Shift+Click takes pointer lock, and in gaming mode a click re-arms
     * it after an Escape unlock while the click still goes to the server.
     * A trusted press or release reporting a modifier that the session does
     * not hold, its keydown having gone elsewhere, carries it: Control and
     * Shift wrap the primary-button transition alone (`_missingChordModifiers`),
     * while Alt (when not AltGr, a non-Alt level shift, or an unmapped Apple
     * Option) is held from a primary, middle, or secondary press (or an
     * entered drag) until the matching release, blur, or Alt keyup so
     * `Alt+Drag` window moves and resizes see Alt at the drag threshold.
     */
    _mouseButtonMovement(event: ButtonMotionEvent): void {
        const raw = event.type === 'pointerrawupdate';
        const sentRaw = !raw && this._rawMotionSeen &&
            (event.type === 'mousemove' || event.type === 'pointermove');
        if (event.type === 'mousemove') this._rawMotionSeen = false;
        if (this.buttonMask === 0 && event.target !== this.element) {
            return;
        }
        this._noteScreenAnchor(event);
        if (!raw) {
            if (this.inputAttached && !this.use_browser_cursors && !this._trackpadMode) {
                this.cursorDiv.style.display = 'block';
                this.element.style.setProperty('cursor', 'none', 'important');
            }
            let { clientX: visualClientX, clientY: visualClientY } = this._mousePosition(event);
            if (event.getPredictedEvents && typeof event.getPredictedEvents === 'function') {
                const predictedEvents = event.getPredictedEvents();
                if (predictedEvents.length > 0) {
                    const lastPredictedEvent = predictedEvents[predictedEvents.length - 1];
                    visualClientX = lastPredictedEvent.clientX;
                    visualClientY = lastPredictedEvent.clientY;
                }
            }
            if (this.inputAttached && !this.use_browser_cursors && !this._trackpadMode) {
                this._updateCursorPosition(visualClientX, visualClientY);
            }
            this._latestMouseX = visualClientX;
            this._latestMouseY = visualClientY;
        }
        if (this._trackpadMode || sentRaw) return;
        const dpr_for_input_coords = this._inputDpr();
        const down = (event.type === 'mousedown' || event.type === 'pointerdown' ? 1 : 0);
        // An engine without the AltGraph flag reports AltGr as Ctrl+Alt.
        const altGraph = (typeof event.getModifierState === 'function' && event.getModifierState('AltGraph')) ||
            this._keysymHeld(KeyTable.XK_ISO_Level3_Shift);
        if (down) {
            this._releaseDesyncedModifiers(event);
            // The press must not overtake the Control the Windows AltGr timer still holds back.
            if (this._altGrArmed && event.ctrlKey && !altGraph) {
                this._altGrArmed = false;
                clearTimeout(this._altGrTimeout);
                this._sendKeyEvent(KeyTable.XK_Control_L, "ControlLeft", true);
            }
        }
        if (down && event.target === this.element && document.activeElement !== this.element) {
            this._focusCompositionHost();
        }
        if (down && event.button === 0 && event.target === this.element && !this._isStreamLocked() &&
            !this._serverCaret) {
            this._anchorComposition(event.clientX, event.clientY);
        }
        var mtype: 'm' | 'm2' = "m";
        let relX = 0;
        let relY = 0;
        let canvas = elementByTag('videoCanvas', 'canvas');
        let videoEle = elementByTag('stream', 'video');
        if (event.type === 'mousedown' || event.type === 'mouseup' || event.type === 'pointerdown' || event.type === 'pointerup' || event.type === 'pointercancel') {
            if (event.button === 1) { 
                event.preventDefault(); 
            } 
            if (event.button === 3) {
                event.preventDefault();
            } else if (event.button === 4) {
                event.preventDefault();
            }
        }
        if (down && event.button === 0 && event.ctrlKey && event.shiftKey && this.shortcutsEnabled) {
            const eventTarget = event.target;
            const targetElement = this._streamLockTargets().find((el: Element): boolean => el === eventTarget) ?? this.element;
            const lock = (): void => this._requestPointerLock(targetElement, lock,
                (err: Error): void => console.error("Pointer lock failed:", err));
            lock();
            event.preventDefault();
            return;
        }
        if (down && event.button === 0 && this.gamingMode) {
            this._armPointerLock();
        }
        if (this._isStreamLocked()) {
            mtype = "m2";
            relX = event.movementX || 0;
            relY = event.movementY || 0;
        } else if (event.type === 'mousemove' || event.type === 'pointermove' || raw ||
                   event.type === 'mousedown' || event.type === 'mouseup' ||
                   event.type === 'pointerdown' || event.type === 'pointerup') {
            const { clientX, clientY } = this._mousePosition(event);
            if (this._applySinkCoordinates(clientX, clientY, canvas, videoEle,
                                           event.screenX, event.screenY)) {
                // Mapped through the sink; this.x/this.y are set.
            } else {
                if (!this.m) {
                    this._windowMath();
                }
                if (this.m) {
                    const rx = this._clientToServerX(clientX) * dpr_for_input_coords;
                    const ry = this._clientToServerY(clientY) * dpr_for_input_coords;
                    if (!this._mapToLayout(rx, ry,
                            this.m.mouseMultiX * dpr_for_input_coords,
                            this.m.mouseMultiY * dpr_for_input_coords,
                            event.screenX, event.screenY)) {
                        this.x = _streamPixel(rx, this.m.mouseMultiX * dpr_for_input_coords);
                        this.y = _streamPixel(ry, this.m.mouseMultiY * dpr_for_input_coords);
                        this._holdToDisplay();
                    }
                } else {
                    this.x = 0; this.y = 0;
                }
            }
        }
        // Pen pointer events drive the mask too: their preventDefault()
        // suppresses the compatibility mousedown.
        let mask = 0;
        if (event.type === 'mousedown' || event.type === 'mouseup' ||
            ((event.type === 'pointerdown' || event.type === 'pointerup') && event.button >= 0)) {
            mask = 1 << this._pressedButton(event, down);
            if (down) {
                this.buttonMask |= mask;
            } else {
                this.buttonMask &= ~mask;
            }
        } else if (event.target === this.element) {
            // Motion over the stream states which buttons are down instead of
            // accumulating transitions. Each display page runs an `Input` of
            // its own against one remote pointer, so a held drag that crosses
            // between them reaches a page that never saw the press and leaves
            // one that never sees the release; the buttons the event reports
            // are the physical state either way. A pen cancel arrives here
            // too, ending contact with no pointerup to follow.
            this.buttonMask = this._controlClickButtons(_wireButtons(event.buttons));
        }
        const outX = (mtype === "m2") ? relX : this.x;
        const outY = (mtype === "m2") ? relY : this.y;
        const pen = this._penFields(event);
        const alt = pen === null && event.isTrusted && event.altKey && !altGraph &&
            (!(browser.isMac() || browser.isIOS()) || Input.macOptionAsAlt) &&
            !this._altKeysymShiftsLevel();
        if (event.type === 'mousemove' || event.type === 'pointermove' || raw) {
            if (this._pointerAltHeld() && (!alt || (this.buttonMask & 0x7) === 0)) {
                this._flushCoalescedMouseMove();
                this._releasePointerAlt();
            } else if ((this.buttonMask & 0x7) !== 0 && alt &&
                       !this._keysymHeld(KeyTable.XK_Alt_L, KeyTable.XK_Alt_R)) {
                this._flushCoalescedMouseMove();
                this._sendKeyEvent(KeyTable.XK_Alt_L, POINTER_ALT_CODE, true);
            }
            this._queueCoalescedMouseMove(pen === null ? mtype : "pn", outX, outY, this.buttonMask, pen ?? undefined);
        } else {
            this._flushCoalescedMouseMove();
            const buttonAlt = (mask & 0x7) !== 0 && alt;
            if (!down && !alt && this._pointerAltHeld()) {
                this._releasePointerAlt();
            }
            const missingMods = pen === null && event.isTrusted && (mask === 1 || buttonAlt)
                ? this._missingChordModifiers({
                    ctrl: mask === 1 && event.ctrlKey && !altGraph,
                    alt: !down && buttonAlt && !this._pointerAltHeld(),
                    meta: false,
                    shift: mask === 1 && event.shiftKey,
                })
                : [];
            for (const m of missingMods) this.send("kd," + m);
            if (down && buttonAlt && !this._keysymHeld(KeyTable.XK_Alt_L, KeyTable.XK_Alt_R)) {
                this._sendKeyEvent(KeyTable.XK_Alt_L, POINTER_ALT_CODE, true);
            }
            if (pen !== null) {
                this._sendPointer([ "pn", outX, outY, pen ], false);
            } else if (mtype === "m2") {
                const moved = this._relativeToServer(outX, outY);
                this._sendPointer([ "m2", moved[0], moved[1], this.buttonMask, 0 ], false);
            } else {
                this._sendPointer([ "m", outX, outY, this.buttonMask, 0 ], false);
            }
            for (const m of missingMods.reverse()) this.send("ku," + m);
            if (!down && this._pointerAltHeld() && (this.buttonMask & 0x7) === 0) {
                this._releasePointerAlt();
            }
        }
    }

    /**
     * Where an event has the pointer. A mouse event names whole CSS pixels,
     * each several of a dense or zoomed page's device pixels, and in Chromium
     * the pointer event dispatched just ahead of it the exact position: that
     * is taken while the two are within the same CSS pixel, so a press lands
     * on the pixel the pointer is on. At a ratio of 1 a CSS pixel is a device
     * pixel, and an event's own whole position names it.
     * @param event
     * @returns The position, in client coordinates.
     */
    _mousePosition(event: ButtonMotionEvent): PointerPosition {
        const exact = this._mousePointer;
        return exact && window.devicePixelRatio !== 1 && event.type.startsWith('mouse') &&
            Math.abs(exact.clientX - event.clientX) < 1 && Math.abs(exact.clientY - event.clientY) < 1 ? exact : event;
    }

    /**
     * Sends motion now, or holds it for the rest of `MOTION_SEND_INTERVAL_MS`
     * after the last motion message, so a 1000 Hz mouse cannot congest the
     * uplink and the server's input loop while a sample is never held longer
     * than that: relative deltas held together sum, an absolute position
     * replaces the one held, and a mode change flushes first. A transport
     * holding more than `MOTION_BACKLOG_BYTES` (`motionBacklog`) is not
     * draining, so motion then waits for the next animation frame instead.
     * @param mtype
     * @param x CSS-pixel delta under lock, else the mapped position.
     * @param y
     * @param buttonMask
     * @param pen A pen's fields (`_penFields`), whose `pn` motion replaces the one held as `m` does.
     */
    _queueCoalescedMouseMove(mtype: 'm' | 'm2' | 'pn', x: number, y: number, buttonMask: number, pen?: string): void {
        if (mtype === "m2") {
            if (this._pendingMove && this._pendingMove.mtype === "m2") {
                this._pendingMove.x += x;
                this._pendingMove.y += y;
                this._pendingMove.buttonMask = buttonMask;
            } else {
                this._flushCoalescedMouseMove();
                this._pendingMove = { mtype: "m2", x: x, y: y, buttonMask: buttonMask };
            }
        } else {
            if (this._pendingMove && this._pendingMove.mtype !== mtype) {
                this._flushCoalescedMouseMove();
            }
            this._pendingMove = { mtype, x, y, buttonMask, pen };
        }
        if (this._moveFlushScheduled) return;
        const wait = MOTION_SEND_INTERVAL_MS - (performance.now() - (this._lastMotionSend || 0));
        const backedUp = typeof this.motionBacklog === 'function' &&
            this.motionBacklog() > MOTION_BACKLOG_BYTES;
        if (wait <= 0 && !backedUp) {
            this._flushCoalescedMouseMove();
            return;
        }
        this._moveFlushScheduled = true;
        const flush = (): void => {
            this._moveFlushScheduled = false;
            this._flushCoalescedMouseMove();
        };
        if (backedUp && window.requestAnimationFrame) {
            window.requestAnimationFrame(flush);
        } else {
            setTimeout(flush, Math.max(0, wait));
        }
    }

    /** Sends the queued motion; a relative move that quantizes to (0, 0) is dropped and its remainder stays for the next send. */
    _flushCoalescedMouseMove(): void {
        const m = this._pendingMove;
        if (!m) return;
        this._pendingMove = null;
        if (m.mtype === "m2") {
            const moved = this._relativeToServer(m.x, m.y);
            if (moved[0] === 0 && moved[1] === 0) return;
            this._sendPointer([ m.mtype, moved[0], moved[1], m.buttonMask, 0 ], true);
        } else {
            this._sendPointer([ m.mtype, m.x, m.y, m.pen ?? `${m.buttonMask},0` ], true);
        }
        this._lastMotionSend = performance.now();
    }

    /**
     * Pointer motion from `pointerrawupdate`, which the engine dispatches as
     * each sample arrives rather than at the next frame the way `mousemove`
     * and `pointermove` are; the engines that fire it (Chromium, Gecko) do so
     * only in a secure context, and elsewhere those events carry the motion
     * as before. Its movement already sums what it coalesced, and a held
     * button's coalesced positions go out as well (`_sendCoalescedContact`).
     * In a frame its position is taken only while `_checkRawPositions` holds.
     * One that comes after the `pointermove` of its sample is compared before
     * it is sent: found misplaced, it gives way to the position of its
     * pointer's last `pointermove`, unless the buttons have changed since.
     * One older than the last motion the frame-aligned events carried is
     * dropped.
     * @param event
     */
    _handleRawPointerUpdate(event: PointerEvent): void {
        const locked = this._isStreamLocked();
        if (this._framed && !locked) {
            this._rawEvents.push(event);
            const frame = this._frameEvents.filter(
                (move: PointerEvent): boolean => move.pointerId === event.pointerId).at(-1);
            const trusted = this._rawPositions === true;
            if (frame) this._judgeRawPositions(event.pointerId);
            this._frameEvents = _dropOlder(this._frameEvents, event);
            if (frame && trusted && !this._rawPositions) {
                this._rawMotionSeen = false;
                this._frameSentTime = frame.timeStamp;
                if (frame.pointerType !== 'touch' && frame.buttons === event.buttons) {
                    this._mouseButtonMovement(frame);
                }
                return;
            }
            if (event.timeStamp < this._frameSentTime) return;
        }
        if (this._rawPositions !== true && !locked) return;
        if (event.pointerType === 'touch') {
            this._trackpadRawUpdate(event);
            return;
        }
        if (event.pointerType !== 'mouse' && event.pointerType !== 'pen') return;
        this._rawMotionSeen = true;
        this._sendCoalescedContact(event, this._frameSentTime);
        this._mouseButtonMovement(event);
    }

    /**
     * Holds `pointerrawupdate` positions in a frame to what the engine shows:
     * Chromium reports their client coordinates there, coalesced ones too, in
     * the top-level page's viewport, while `pointermove` reports them in the
     * frame's own, so the pointer would sit off by the frame's offset in that
     * page between presses, and a held drag and a trackpad finger would leap
     * by it. Screen coordinates take no part: Brave derives each event's from
     * its own client coordinates against fingerprinting, so there the
     * misplaced ones agree. Raw positions are taken once a sample both events
     * report agrees (`_judgeRawPositions`), and until one does not, since the
     * frame can move; otherwise the frame-aligned events carry the motion, the
     * first of them sent even after a raw update went out, since that update
     * was the one found misplaced, and a held drag's positions the
     * `pointermove` coalesced go out from it as they would from the raw update
     * (`_sendCoalescedContact`). The `pointermove` that first bears raw
     * positions out carries its own motion as well, since no raw update sent
     * it. This listens in the capture phase, ahead of the element's pen
     * handler, which needs the decision. A top-level page takes raw positions
     * without the check, and so does pointer lock anywhere, which sends only
     * the raw movement, never misreported: both events repeat one frozen
     * position there, so neither is compared.
     * @param event A `pointermove` on the frame's window.
     */
    _checkRawPositions(event: PointerEvent): void {
        if (this._isStreamLocked()) return;
        const trusted = this._rawPositions === true;
        this._frameEvents.push(event);
        this._judgeRawPositions(event.pointerId);
        this._rawEvents = _dropOlder(this._rawEvents, event);
        if (trusted && this._rawPositions) return;
        // The raw update just sent may be the misplaced one: let this frame's mousemove correct it.
        this._rawMotionSeen = false;
        this._frameSentTime = event.timeStamp;
        if (event.pointerType === 'mouse') this._sendCoalescedContact(event);
    }

    /**
     * Decides `_rawPositions` by the newest sample time the kept
     * `pointermove`s and raw updates of one pointer share: a sample has one
     * time in both, and on a busy page thread either event may have coalesced
     * the other's sample with newer ones, so all of each are looked at. Where
     * they share none, the decision stands. Engines round the time, so where several samples
     * share it, two in one place may be different samples and leave the
     * decision as it is, while none in one place refuses raw positions.
     * @param pointerId
     */
    _judgeRawPositions(pointerId: number): void {
        const samples = (events: PointerEvent[]): PointerEvent[] =>
            events.filter((event: PointerEvent): boolean => event.pointerId === pointerId).flatMap(_samplesOf);
        const raws = samples(this._rawEvents), moves = samples(this._frameEvents);
        const rawTimes = new Set(raws.map((raw: PointerEvent): number => raw.timeStamp));
        const shared = moves.filter((sample: PointerEvent): boolean => rawTimes.has(sample.timeStamp)).at(-1);
        if (!shared) return;
        const atThatTime = (sample: PointerEvent): boolean => sample.timeStamp === shared.timeStamp;
        const rawThen = raws.filter(atThatTime), movesThen = moves.filter(atThatTime);
        const agrees = movesThen.some((sample: PointerEvent): boolean =>
            rawThen.some((raw: PointerEvent): boolean => Math.abs(raw.clientX - sample.clientX) < 1 &&
                Math.abs(raw.clientY - sample.clientY) < 1));
        if (!agrees || (rawThen.length === 1 && movesThen.length === 1)) this._rawPositions = agrees;
    }

    /**
     * While a button or a pen's tip is down, sends the positions an event
     * coalesced ahead of its own (a busy page thread, a digitizer faster than
     * the page), one per `MOTION_SEND_INTERVAL_MS` of their own time, so a
     * stroke keeps its shape; hovering, only the newest position matters, and
     * under pointer lock the event's movement already sums them. They go out
     * as they are read, outside the spacing live motion keeps: they are late
     * already, their own time bounds their rate, and a spacing they started
     * would hold back the event's own position, the newest.
     * @param event
     * @param after The time up to which samples have been sent already, NaN for none.
     */
    _sendCoalescedContact(event: PointerEvent, after: number = Number.NaN): void {
        if (event.buttons === 0 || typeof event.getCoalescedEvents !== 'function' ||
            this._isStreamLocked()) {
            return;
        }
        const samples = event.getCoalescedEvents();
        const flushScheduled = this._moveFlushScheduled, lastSend = this._lastMotionSend;
        this._moveFlushScheduled = true;
        let last = -Infinity;
        for (let i = 0; i + 1 < samples.length; i++) {
            if (samples[i].timeStamp <= after || samples[i].timeStamp - last < MOTION_SEND_INTERVAL_MS) continue;
            last = samples[i].timeStamp;
            this._mouseButtonMovement(samples[i]);
            this._flushCoalescedMouseMove();
        }
        this._moveFlushScheduled = flushScheduled;
        this._lastMotionSend = lastSend;
    }

    /**
     * Sends one pointer message, numbered in order of sending so the server can
     * drop an absolute position that arrives after a later message: motion may
     * travel a channel that keeps no order, buttons and wheel always the ordered one.
     * @param fields Type and what it carries: x, y, button mask, wheel magnitude; or every finger.
     * @param motion Whether the message is coalesced motion.
     */
    _sendPointer(fields: (string | number)[], motion: boolean): void {
        const [type, x, y] = fields;
        if (type === "m2" ? x !== 0 || y !== 0 : x !== this._echo?.x || y !== this._echo?.y) this._takePointerBack();
        this._pointerSeq += 1;
        const message = fields.join(",") + "," + this._pointerSeq;
        ((motion && this.sendMotion) || this.send)(message);
        if (this._trackpadMode && !this._echoComposited && fields[0] === "m2" &&
            typeof fields[1] === "number" && typeof fields[2] === "number" && (fields[1] !== 0 || fields[2] !== 0)) {
            this._echoDeltas.push([this._pointerSeq, fields[1], fields[2]]);
            if (this._echoDeltas.length > POINTER_ECHO_DELTAS_MAX) {
                const [, dx, dy] = this._echoDeltas.shift()!;
                if (this._echo) [this._echo.x, this._echo.y] = this._echoStep(this._echo.x, this._echo.y, dx, dy);
            }
            this._placeEchoCursor();
        }
    }

    /** Pen pointer events feed the mouse path; a mouse arrives as mouse events, at the position noted here (`_mousePosition`). */
    _handlePointerDown(event: PointerEvent): void {
        if (event.pointerType !== 'pen') {
            this._mousePointer = event;
            return;
        }
        event.preventDefault();
        this._mouseButtonMovement(event);
    }

    /**
     * Pen pointer motion, see `_handlePointerDown`. Where no
     * `pointerrawupdate` carried it (Safari, whose Apple Pencil reports four
     * times as often as the frames this event is held for), the tip's
     * coalesced positions go out from here.
     */
    _handlePointerMove(event: PointerEvent): void {
        if (event.pointerType !== 'pen') {
            this._mousePointer = event;
            return;
        }
        if (!this._rawMotionSeen) this._sendCoalescedContact(event);
        this._mouseButtonMovement(event);
    }
 
    /** Pen pointer release and cancel, see `_handlePointerDown`. */
    _handlePointerUp(event: PointerEvent): void {
        if (event.pointerType !== 'pen') {
            this._mousePointer = event;
            return;
        }
        this._mouseButtonMovement(event);
    }

    /**
     * Trackpad emulation: one finger moves the pointer relatively, a tap
     * clicks, a tap then a touch that moves drags, two fingers scroll or
     * pinch (`_twoFingerMove`), and a two-finger tap right-clicks, as does a
     * finger that rests `LONG_PRESS_MS` without moving and lifts: the click
     * waits for the lift, so a finger that rests and then moves only moves
     * the pointer. Every payload is relative motion.
     *
     * A tap presses the button as the finger lifts and releases it
     * `TRACKPAD_TAP_HOLD_MS` later, so only the release waits on the window in
     * which the next touch decides what the tap was: a touch landing inside
     * it takes the held button over as a drag, and one that lifts without
     * moving ends the click and adds a second, a double click. A second
     * finger landing ends the hold first, so a scroll never runs with the
     * button down.
     *
     * A three-finger tap is a middle click. When a gesture of two or more
     * fingers drops to one, that finger moves the pointer on from where it
     * then is, once `TRACKPAD_HANDOFF_MS` have passed, and never taps.
     */
    _handleTrackpadEvent(event: TouchEvent): void {
        if (this._targetHasClass(event.target, WHITELIST_CLASS)) return;
        event.preventDefault();
        event.stopPropagation();

        const type = event.type;
        const changedTouches = event.changedTouches;

        if (type === 'touchstart') {
            this._forgetLiftedTouches(this._trackpadTouches, event);
            for (const touch of changedTouches) {
                this._trackpadTouches.set(touch.identifier, {
                    id: touch.identifier,
                    startT: event.timeStamp,
                    startX: touch.clientX, startY: touch.clientY,
                    lastX: touch.clientX, lastY: touch.clientY,
                    lastT: event.timeStamp, speed: null,
                    moved: false
                });
            }

            const touchCount = this._trackpadTouches.size;

            if (touchCount === 1) {
                if (this._trackpadReleaseTimer !== null) {
                    clearTimeout(this._trackpadReleaseTimer);
                    this._trackpadReleaseTimer = null;
                    this._trackpadGestureMode = 'dragging';
                } else {
                    this._trackpadGestureMode = 'moving';
                }
            }
            else if (touchCount === 2) {
                this._trackpadReleaseButton();
                this._trackpadGestureMode = 'scrolling';
                const [a, b] = this._trackpadTouches.values();
                this._twoFingerStart(a.lastX, a.lastY, b.lastX, b.lastY);
            }
            else {
                this._trackpadReleaseButton();
                this._trackpadGestureMode = touchCount === 3 ? 'three' : 'completed';
                this._twoFinger = null;
            }
        }
        else if (type === 'touchmove') {
            for (const touch of this._trackpadTouches.values()) {
                if (!touch.moved) {
                    // A finger that reported nothing carries no client position, so its travel is NaN and it stays unmoved.
                    const reported = Array.from(changedTouches).find((t: Touch): boolean => t.identifier === touch.id);
                    const dx = (reported ? reported.clientX : Number.NaN) - touch.startX;
                    const dy = (reported ? reported.clientY : Number.NaN) - touch.startY;
                    if (dx * dx + dy * dy > this._TAP_THRESHOLD_DISTANCE_SQ) {
                        touch.moved = true;
                    }
                }
            }

            if (this._trackpadGestureMode === 'moving' || this._trackpadGestureMode === 'dragging') {
                const touchData = this._trackpadTouches.values().next().value;
                const changedTouch = touchData &&
                    Array.from(changedTouches).find((t: Touch): boolean => t.identifier === touchData.id);
                if (changedTouch) {
                    this._trackpadMove(touchData, changedTouch.clientX, changedTouch.clientY,
                                       event.timeStamp);
                }
            } else {
                for (const changed of changedTouches) {
                    const data = this._trackpadTouches.get(changed.identifier);
                    if (data) { data.lastX = changed.clientX; data.lastY = changed.clientY; }
                }
                if (this._trackpadGestureMode === 'scrolling' && this._trackpadTouches.size === 2) {
                    const [a, b] = this._trackpadTouches.values();
                    this._twoFingerMove(a.lastX, a.lastY, b.lastX, b.lastY);
                }
            }
        }
        else if (type === 'touchend' || type === 'touchcancel') {
            const touchCountBeforeEnd = this._trackpadTouches.size;
            const wasTap = type === 'touchend' &&
                !Array.from(this._trackpadTouches.values()).some((t: TrackpadTouch): boolean => t.moved);
            const mode = this._trackpadGestureMode;

            const longPress = touchCountBeforeEnd === 1 && mode === 'moving' && wasTap &&
                event.timeStamp - this._trackpadTouches.values().next().value!.startT >= LONG_PRESS_MS;
            if (((touchCountBeforeEnd === 2 || touchCountBeforeEnd === 3) && wasTap && mode !== 'completed') ||
                longPress) {
                const bit = touchCountBeforeEnd === 3 ? (1 << 1) : (1 << 2);
                this.buttonMask |= bit; this._sendPointer([ "m2", 0, 0, this.buttonMask, 0 ], false);
                setTimeout((): void => { this.buttonMask &= ~bit; this._sendPointer([ "m2", 0, 0, this.buttonMask, 0 ], false); }, 50);
                this._trackpadGestureMode = 'completed';
            }
            else if (touchCountBeforeEnd === 1 && mode === 'moving' && wasTap) {
                this.buttonMask |= 1;
                this._sendPointer([ "m2", 0, 0, this.buttonMask, 0 ], false);
                this._trackpadReleaseTimer = setTimeout((): void => {
                    this._trackpadReleaseTimer = null;
                    this._trackpadReleaseButton();
                }, TRACKPAD_TAP_HOLD_MS);
            }
            else if (touchCountBeforeEnd === 1 && mode === 'dragging') {
                this._trackpadReleaseButton();
                if (wasTap) {
                    this.buttonMask |= 1;
                    this._sendPointer([ "m2", 0, 0, this.buttonMask, 0 ], false);
                    this._trackpadReleaseButton();
                }
            }

            for (const touch of changedTouches) {
                this._trackpadTouches.delete(touch.identifier);
            }

            if (this._trackpadTouches.size === 0) {
                this._trackpadGestureMode = null;
                this._twoFinger = null;
            } else if (this._trackpadTouches.size === 1 && touchCountBeforeEnd > 1) {
                const [left] = this._trackpadTouches.values();
                left.moved = true;
                this._trackpadGestureMode = 'moving';
                this._trackpadHandoffAt = performance.now();
                this._twoFinger = null;
            }
        }
    }

    /**
     * Trackpad motion from `pointerrawupdate`, for the one finger moving the
     * pointer: the engine fires it as the digitizer reports, where `touchmove`
     * waits for the next frame. Both move by the finger's travel since it was
     * last seen, so the touchmove that follows finds nothing left to send.
     * @param event
     */
    _trackpadRawUpdate(event: PointerEvent): void {
        const mode = this._trackpadGestureMode;
        if (!this._trackpadMode || this._trackpadTouches.size !== 1 ||
            (mode !== 'moving' && mode !== 'dragging')) return;
        this._trackpadMove(this._trackpadTouches.values().next().value!, event.clientX, event.clientY,
                           event.timeStamp);
    }

    /**
     * Moves the pointer by a trackpad finger's travel since it was last seen,
     * accelerated by its speed (`trackpadGain`) and scaled by `trackpadSpeed`,
     * unless the hand-off from a multi-finger gesture is still settling. The
     * speed is the travel over the time between the finger's reports that
     * moved it, smoothed over `TRACKPAD_SPEED_TAU_MS`; the fraction of a pixel
     * the gain leaves is carried to the next move (`_relativeToServer`).
     * @param touchData
     * @param x
     * @param y
     * @param t The report's timestamp, in milliseconds.
     */
    _trackpadMove(touchData: { lastX: number; lastY: number; lastT: number; speed: number | null | undefined }, x: number, y: number, t: number): void {
        const dx = x - touchData.lastX;
        const dy = y - touchData.lastY;
        const dt = t - touchData.lastT;
        // A report that brings no travel (a touchmove after the raw updates
        // that carried it) says nothing of the speed.
        if (dt > 0 && (dx !== 0 || dy !== 0)) {
            const instant = Math.hypot(dx, dy) / dt;
            touchData.speed = touchData.speed === null ? instant
                : touchData.speed! + (1 - Math.exp(-dt / TRACKPAD_SPEED_TAU_MS)) * (instant - touchData.speed!);
            touchData.lastT = t;
        }
        if (performance.now() - this._trackpadHandoffAt >= TRACKPAD_HANDOFF_MS) {
            const gain = trackpadGain(touchData.speed || 0) * this.trackpadSpeed;
            const moved = this._relativeToServer(dx * gain, dy * gain);
            if (moved[0] !== 0 || moved[1] !== 0) {
                this._sendPointer([ "m2", moved[0], moved[1], this.buttonMask, 0 ], true);
            }
        }
        touchData.lastX = x;
        touchData.lastY = y;
    }

    /**
     * Sets how far the trackpad moves the pointer for a finger's travel, as a
     * factor on the accelerated gain; the dashboards' setting, persisted by
     * the core as `trackpad_speed`.
     * @param speed Clamped to `TRACKPAD_SPEED_MIN`-`TRACKPAD_SPEED_MAX`.
     */
    setTrackpadSpeed(speed: number): void {
        const v = Number(speed);
        if (!Number.isFinite(v)) return;
        this.trackpadSpeed = Math.min(TRACKPAD_SPEED_MAX, Math.max(TRACKPAD_SPEED_MIN, v));
    }

    /** Releases the left button a trackpad tap or tap-drag holds, and any release still pending for it. */
    _trackpadReleaseButton(): void {
        if (this._trackpadReleaseTimer !== null) {
            clearTimeout(this._trackpadReleaseTimer);
            this._trackpadReleaseTimer = null;
        }
        if (this.buttonMask & 1) {
            this.buttonMask &= ~1;
            this._sendPointer([ "m2", 0, 0, this.buttonMask, 0 ], false);
        }
    }

    /**
     * The box a fixed-size sink presents the stream in, in CSS pixels, or
     * null when no sink applies (auto resolution) or the box cannot be
     * measured, so callers run their device-scaled window math instead. The
     * sink is the ws-core canvas (manual resolution or shared mode) or the
     * wr-core `<video>` (manual resolution; each core has its own flag).
     *
     * `window.streamResolutionDiverged` means the stream is not the size the
     * window math takes it for: the server realized a different resolution than
     * the window-derived request (mode snapping, a rejected mode set), or the
     * request's alignment floored it at a fractional density. CSS times dpr is
     * then not server pixels, and coordinates map through the stream box like
     * manual mode: the canvas buffer on the WebSocket core, the `<video>`
     * intrinsic size on the WebRTC core.
     *
     * ws-core hides `#videoCanvas` while frames are presented on the video or
     * worker sink, which mirrors the canvas box, so a zero-size box means
     * hidden, not resized: the visible mirror (`videoStream`,
     * `videoWorkerCanvas`) is measured instead, else the last valid rect. The
     * mirror lookups are cached since this runs per pointer event; a node
     * that left the DOM (`deactivateVideoWorker`) is re-queried. A `<video>`
     * reports its realized stream size in `videoWidth`/`videoHeight` (the
     * attributes may be unset) and `object-fit: contain` letterboxes the
     * frame inside the element box, so the mapping uses the fitted content
     * box; a canvas reports its buffer.
     * @param canvas
     * @param videoEle
     * @param measureCursor Measure even automatic resolution; wait for decoded video dimensions.
     * @returns
     */
    _sinkBox(canvas: HTMLCanvasElement | null, videoEle: HTMLVideoElement | null, measureCursor: boolean = false): { boxLeft: number; boxTop: number; boxW: number; boxH: number; sinkW: number; sinkH: number } | null {
        const sink = ((measureCursor || window.manual_resolution || this.isSharedMode || window.streamResolutionDiverged) && canvas)
            ? canvas
            : ((measureCursor || window.manualResolution || window.streamResolutionDiverged) && videoEle) ? videoEle : null;
        if (!sink || (measureCursor && isTag(sink, 'video') && !(sink.videoWidth > 0 && sink.videoHeight > 0))) {
            return null;
        }
        let rect = sink.getBoundingClientRect();
        if (!(rect.width > 0 && rect.height > 0)) {
            if (!this._sinkMirrors) {
                this._sinkMirrors = {};
            }
            for (const mirrorId of ['videoStream', 'videoWorkerCanvas']) {
                let mirror = this._sinkMirrors[mirrorId];
                if (!mirror || !mirror.isConnected) {
                    mirror = document.getElementById(mirrorId);
                    this._sinkMirrors[mirrorId] = mirror;
                }
                if (!mirror) continue;
                const mirrorRect = mirror.getBoundingClientRect();
                if (mirrorRect.width > 0 && mirrorRect.height > 0) {
                    rect = mirrorRect;
                    break;
                }
            }
        }
        if (!(rect.width > 0 && rect.height > 0) && this._lastSinkRect) {
            rect = this._lastSinkRect;
        }
        const sinkW = ('videoWidth' in sink ? sink.videoWidth : 0) || sink.width;
        const sinkH = ('videoHeight' in sink ? sink.videoHeight : 0) || sink.height;
        if (rect.width > 0 && rect.height > 0 && sinkW > 0 && sinkH > 0) {
            this._lastSinkRect = rect;
            let boxLeft = rect.left, boxTop = rect.top, boxW = rect.width, boxH = rect.height;
            if (sink.tagName === 'VIDEO' && (sink.style.objectFit || 'contain') !== 'fill') {
                const fit = Math.min(rect.width / sinkW, rect.height / sinkH);
                boxW = sinkW * fit;
                boxH = sinkH * fit;
                boxLeft += (rect.width - boxW) / 2;
                boxTop += (rect.height - boxH) / 2;
            }
            return { boxLeft, boxTop, boxW, boxH, sinkW, sinkH };
        }
        return null;
    }

    /**
     * Notes where this page's viewport sits on the desktop, as the offset from
     * the browser window's own origin so that `window.screenX`/`screenY` alone
     * tracks the window afterwards. Both frames come off one event, so a
     * synthetic one has to carry `screenX`/`screenY` to anchor anything.
     *
     * Two events some distance apart have to report the same offset first:
     * the desktop frame translates the client frame only while nothing scales
     * one and not the other, which page zoom does and screen coordinates in
     * device pixels do. Short of agreement no box is published and a crossing
     * keeps to the overshoot; the distance is what rounding cannot fake.
     *
     * Runs per pointer event; allocation-free.
     */
    _noteScreenAnchor(event: PointerPosition): void {
        const sx = event.screenX, sy = event.screenY;
        if (!Number.isFinite(sx) || !Number.isFinite(sy)) {
            return;
        }
        if (Math.abs(event.clientX - this._sampleClientX) +
            Math.abs(event.clientY - this._sampleClientY) < 8) {
            return;
        }
        const anchorX = sx! - event.clientX, anchorY = sy! - event.clientY;
        const agrees = anchorX === this._sampleAnchorX && anchorY === this._sampleAnchorY;
        this._sampleClientX = event.clientX;
        this._sampleClientY = event.clientY;
        this._sampleAnchorX = anchorX;
        this._sampleAnchorY = anchorY;
        if (!agrees || (anchorX === this._anchorX && anchorY === this._anchorY)) {
            return;
        }
        this._anchorX = anchorX;
        this._anchorY = anchorY;
        this._chromeInsetX = anchorX - (window.screenX || 0);
        this._chromeInsetY = anchorY - (window.screenY || 0);
        this._publishScreenGeometry();
    }

    /**
     * This page's stream box in its own CSS pixels, with the remote pixels per
     * CSS pixel that map into it: the sink box where one applies, else the
     * window math. Both absolute paths are `(client - left) * scale`.
     * @returns The box, or null where none applies.
     */
    _streamBox(): { left: number; top: number; width: number; height: number; scaleX: number; scaleY: number } | null {
        const box = this._sinkBox(elementByTag('videoCanvas', 'canvas'),
                                  elementByTag('stream', 'video'));
        if (box) {
            return { left: box.boxLeft, top: box.boxTop, width: box.boxW, height: box.boxH,
                     scaleX: box.sinkW / box.boxW, scaleY: box.sinkH / box.boxH };
        }
        if (!this.m) {
            this._windowMath();
        }
        if (!this.m) {
            return null;
        }
        const dpr = this._inputDpr();
        return { left: this.m.elementClientX + this.m.mouseOffsetX,
                 top: this.m.elementClientY + this.m.mouseOffsetY,
                 width: this.m.frameW / this.m.mouseMultiX, height: this.m.frameH / this.m.mouseMultiY,
                 scaleX: this.m.mouseMultiX * dpr, scaleY: this.m.mouseMultiY * dpr };
    }

    /**
     * The same box in the desktop's own coordinates, which is what another
     * page needs to place the pointer where this one shows it. Null until an
     * event has anchored the viewport, or with no measurable box.
     * @returns The box, or null until anchored.
     */
    _screenStreamBox(): { originX: number; originY: number; scaleX: number; scaleY: number } | null {
        if (this._chromeInsetX == null) {
            return null;
        }
        const box = this._streamBox();
        if (!box || !(box.scaleX > 0) || !(box.scaleY > 0)) {
            return null;
        }
        return { originX: (window.screenX || 0) + this._chromeInsetX + box.left,
                 originY: (window.screenY || 0) + this._chromeInsetY! + box.top,
                 scaleX: box.scaleX, scaleY: box.scaleY };
    }

    /**
     * Publishes the box above when the layout comes back carrying a different
     * one for this display, which is also what recovers a publish the server
     * dropped. Only while a neighbor exists to map a crossing onto, and never
     * from a shared viewer, which owns no display.
     */
    _publishScreenGeometry(): void {
        if (!this._layout || this.isSharedMode) {
            return;
        }
        const box = this._screenStreamBox();
        if (!box) {
            return;
        }
        const own = this._layout.own;
        if (Math.abs(own.originX - box.originX) < 1 &&
            Math.abs(own.originY - box.originY) < 1 &&
            Math.abs(own.scaleX - box.scaleX) < 1e-3 &&
            Math.abs(own.scaleY - box.scaleY) < 1e-3) {
            return;
        }
        this.send(`vp,${box.originX.toFixed(2)},${box.originY.toFixed(2)},` +
                  `${box.scaleX.toFixed(4)},${box.scaleY.toFixed(4)}`);
    }

    /**
     * Watches the box while a neighboring display exists: a browser window the
     * user drags elsewhere fires nothing this page listens for, and the next
     * crossing would be placed against where the window used to be.
     */
    _watchScreenGeometry(on: boolean): void {
        if (on && !this._geometryTimer) {
            this._geometryTimer = setInterval((): void => this._publishScreenGeometry(), 1000);
            this._publishScreenGeometry();
        } else if (!on && this._geometryTimer) {
            clearInterval(this._geometryTimer);
            this._geometryTimer = null;
        }
    }

    /**
     * Maps a client position through the sink box into `this.x`/`this.y`.
     * A position past the box during a cross-display drag maps into the
     * neighboring display's region; otherwise it clamps to this display.
     * @param [screenX] Desktop position of the same point, which
     *     places a crossing on the neighbor's box exactly.
     * @param [screenY]
     * @returns False when no sink applies.
     */
    _applySinkCoordinates(clientX: number, clientY: number, canvas: HTMLCanvasElement | null, videoEle: HTMLVideoElement | null, screenX?: number, screenY?: number): boolean {
        const box = this._sinkBox(canvas, videoEle);
        if (!box) {
            return false;
        }
        const scaleX = box.sinkW / box.boxW;
        const scaleY = box.sinkH / box.boxH;
        const rx = (clientX - box.boxLeft) * scaleX;
        const ry = (clientY - box.boxTop) * scaleY;
        if (this._mapToLayout(rx, ry, scaleX, scaleY, screenX, screenY)) {
            return true;
        }
        this.x = Math.max(0, Math.min(box.sinkW, _streamPixel(rx, scaleX)));
        this.y = Math.max(0, Math.min(box.sinkH, _streamPixel(ry, scaleY)));
        this._holdToDisplay();
        return true;
    }

    /**
     * Sets the extended-desktop layout the mapping above uses: display
     * rectangles in remote pixels, keyed by display id, each carrying the
     * owning page's CSS-to-remote `scale` where known, and its stream box in
     * desktop coordinates where that page has published one. Fewer than two
     * valid rectangles (or no entry for `ownId`) disables cross-display
     * mapping.
     * @param layouts The rectangles keyed by display id, or null to disable
     * mapping.
     * @param ownId Display id this page renders.
     */
    setDisplayLayouts(layouts: DisplayLayouts | null, ownId: string): void {
        this._layout = null;
        if (!layouts || typeof layouts !== 'object') {
            this._watchScreenGeometry(false);
            return;
        }
        const rects: LayoutRect[] = [];
        let own: LayoutRect | null = null;
        for (const id in layouts) {
            const entry = layouts[id];
            if (!entry) continue;
            const x = Number(entry.x), y = Number(entry.y);
            const w = Number(entry.w), h = Number(entry.h);
            if (!Number.isFinite(x) || !Number.isFinite(y) || !(w > 0) || !(h > 0)) {
                continue;
            }
            const scale = Number(entry.scale);
            const rect = { x, y, w, h,
                           scale: (Number.isFinite(scale) && scale > 0) ? scale : 0,
                           originX: 0, originY: 0, scaleX: 0, scaleY: 0 };
            const originX = Number(entry.originX), originY = Number(entry.originY);
            const scaleX = Number(entry.scaleX), scaleY = Number(entry.scaleY);
            if (Number.isFinite(originX) && Number.isFinite(originY) &&
                scaleX > 0 && scaleY > 0) {
                rect.originX = originX;
                rect.originY = originY;
                rect.scaleX = scaleX;
                rect.scaleY = scaleY;
            }
            rects.push(rect);
            if (id === ownId) own = rect;
        }
        if (!own || rects.length < 2) {
            this._watchScreenGeometry(false);
            return;
        }
        // Two boxes that overlap on the desktop cannot both be under the
        // pointer, and an engine reporting screen coordinates relative to its
        // own window publishes exactly such boxes; the overshoot stands there.
        for (let i = 0; i < rects.length; i++) {
            const r = rects[i];
            r.crossable = r !== own && !this._boxesOverlap(own, r);
        }
        this._layout = { own, rects, ownX: own.x, ownY: own.y, ownW: own.w, ownH: own.h };
        this._watchScreenGeometry(true);
    }

    /**
     * Whether the desktop boxes two layout entries published intersect by
     * more than a pixel: windows placed edge to edge meet on a fraction, since
     * a letterboxed box starts on one.
     */
    _boxesOverlap(a: LayoutRect, b: LayoutRect): boolean {
        if (!(a.scaleX > 0) || !(a.scaleY > 0) || !(b.scaleX > 0) || !(b.scaleY > 0)) {
            return false;
        }
        return a.originX + 1 < b.originX + b.w / b.scaleX &&
               b.originX + 1 < a.originX + a.w / a.scaleX &&
               a.originY + 1 < b.originY + b.h / b.scaleY &&
               b.originY + 1 < a.originY + a.h / a.scaleY;
    }

    /**
     * Holds a position that stays on this display to its pixels while it has
     * a neighbor, whose first column or row is the one after its last.
     */
    _holdToDisplay(): void {
        const L = this._layout;
        if (!L) return;
        this.x = Math.max(0, Math.min(L.ownW - 1, this.x));
        this.y = Math.max(0, Math.min(L.ownH - 1, this.y));
    }

    /** Whether a desktop position sits on the stream box `rect`'s page published. */
    _overNeighbor(rect: LayoutRect, screenX?: number, screenY?: number): boolean {
        if (!rect.crossable || !(rect.scaleX > 0) || !(rect.scaleY > 0) ||
            !Number.isFinite(screenX) || !Number.isFinite(screenY)) {
            return false;
        }
        return screenX! >= rect.originX && screenX! <= rect.originX + rect.w / rect.scaleX &&
               screenY! >= rect.originY && screenY! <= rect.originY + rect.h / rect.scaleY;
    }

    /**
     * Maps a raw own-display position (remote pixels, unclamped) that left
     * this display's rectangle onto the neighboring display, into
     * `this.x`/`this.y` still relative to this display's origin (the wire
     * coordinate space; the server adds this display's offset).
     *
     * A pointer physically over the neighbor's stream box takes both axes
     * from that box: the two pages sit at their own desktop origins, and a
     * position still inside this page's own height says nothing about where
     * the pointer is on the other one.
     *
     * Short of that box -- a page that published none, a pointer in the gap
     * between two windows, or two boxes that overlap -- the overshoot
     * converts at the neighbor's own CSS-to-remote scale: a captured drag
     * keeps streaming this page CSS pixels while the pointer physically
     * travels the neighbor page, whose pixels they are. The result clamps to
     * the union of display rectangles, the way a multihead X server bounds
     * its pointer, so an edge with no neighbor still pins and the dead corner
     * beside a shorter display stays unreachable.
     *
     * Only a drag that has been on the picture leaves it. A pointer that holds
     * no button past the box is over the bars or the margin beside it, and a
     * press there stays on this display with the release that follows.
     *
     * Runs per pointer event; allocation-free.
     * @param rx Own-scale remote X, relative to this display.
     * @param ry Own-scale remote Y.
     * @param sxOwn This page's remote pixels per CSS pixel, X.
     * @param syOwn Same for Y.
     * @param [screenX] Desktop position of the same point.
     * @param [screenY]
     * @returns False where the position stays on this display, or with no
     *     multi-display layout, so the caller keeps its single-display
     *     behavior.
     */
    _mapToLayout(rx: number, ry: number, sxOwn: number, syOwn: number, screenX?: number, screenY?: number): boolean {
        const L = this._layout;
        if (!L) return false;
        const inside = rx >= 0 && rx <= L.ownW && ry >= 0 && ry <= L.ownH;
        if (inside || this.buttonMask === 0) this._onPicture = inside;
        if (inside || !this._onPicture) return false;
        let gx = L.ownX + rx;
        let gy = L.ownY + ry;
        // The display nearest the raw point owns the overshoot's scale.
        let target = null, bestD = Infinity;
        for (let i = 0; i < L.rects.length; i++) {
            const r = L.rects[i];
            if (r === L.own) continue;
            const dx = gx < r.x ? r.x - gx : (gx > r.x + r.w ? gx - (r.x + r.w) : 0);
            const dy = gy < r.y ? r.y - gy : (gy > r.y + r.h ? gy - (r.y + r.h) : 0);
            const d = dx * dx + dy * dy;
            if (d < bestD) { bestD = d; target = r; }
        }
        if (target && this._overNeighbor(target, screenX, screenY)) {
            gx = target.x + (screenX! - target.originX) * target.scaleX;
            gy = target.y + (screenY! - target.originY) * target.scaleY;
        } else if (target && target.scale > 0 && sxOwn > 0 && syOwn > 0) {
            const kx = target.scale / sxOwn;
            const ky = target.scale / syOwn;
            if (rx > L.ownW) gx = L.ownX + L.ownW + (rx - L.ownW) * kx;
            else if (rx < 0) gx = L.ownX + rx * kx;
            if (ry > L.ownH) gy = L.ownY + L.ownH + (ry - L.ownH) * ky;
            else if (ry < 0) gy = L.ownY + ry * ky;
        }
        // Onto the nearest display's last pixel, not its exclusive edge: a
        // neighbor shorter than this display leaves a corner belonging to
        // neither, and the edge itself is the first column of that gap.
        let cx = gx, cy = gy;
        bestD = Infinity;
        for (let i = 0; i < L.rects.length; i++) {
            const r = L.rects[i];
            const rr = r.x + r.w - 1, rb = r.y + r.h - 1;
            const px = gx < r.x ? r.x : (gx > rr ? rr : gx);
            const py = gy < r.y ? r.y : (gy > rb ? rb : gy);
            const dx = gx - px, dy = gy - py;
            const d = dx * dx + dy * dy;
            if (d < bestD) { bestD = d; cx = px; cy = py; }
        }
        this.x = Math.round(cx - L.ownX);
        this.y = Math.round(cy - L.ownY);
        return true;
    }

    /**
     * Device pixel ratio to map client coordinates by, or 1 wherever the stream
     * is already realized in CSS pixels and the sink box carries the scale.
     */
    _inputDpr(): number {
        if (window.manual_resolution || window.manualResolution || this.isSharedMode) {
            return 1;
        }
        return this._streamDensity || (this.useCssScaling ? 1 : (window.devicePixelRatio || 1));
    }

    /**
     * Stream pixels per CSS pixel in the fitted content box. The requested
     * density is only a fallback before a sink can be measured: a manual
     * resolution, a capped stream, or a shared viewer can draw at a different
     * scale. Cursor pixels and hotspots use that scale; input keeps its own
     * mapping so this measurement never adds layout work to pointer motion.
     * @returns
     */
    _cursorDensity(): number {
        const box = this._sinkBox(elementByTag('videoCanvas', 'canvas'),
                                  elementByTag('stream', 'video'), true);
        if (box) return Math.max(box.sinkW / box.boxW, box.sinkH / box.boxH);
        if (this._streamDensity) {
            return this._streamDensity;
        }
        return this.useCssScaling ? 1 : (window.devicePixelRatio || 1);
    }

    /** Redraws a cached cursor only when its displayed scale changes. */
    _refreshCursorScale(): void {
        const density = this._cursorDensity();
        if (density === this._lastCursorDensity) return;
        this._lastCursorDensity = density;
        if (!this.inputAttached) return;
        if (this.use_browser_cursors && !this._trackpadMode && !this._echo) {
            this._updateBrowserCursor();
        } else {
            this._drawAndScaleCursor();
        }
    }

    /**
     * Follows CSS geometry and decoded dimensions even with a stationary
     * pointer. A canvas buffer can resize without changing its CSS box, and
     * a video can receive its first frame after its box is already laid out.
     * Both transports keep their canonical sinks for the input lifetime;
     * WebSocket mirrors share the canonical canvas style and buffer size.
     */
    _watchCursorScale(): void {
        if (typeof ResizeObserver !== 'undefined') {
            this._cursorResizeObserver = new ResizeObserver((): void => {
                this._refreshCursorScale();
                // A frame later: the padding resizes what is observed here.
                requestAnimationFrame(() => this._followOverlaySize());
            });
            this._cursorResizeObserver.observe(this.element);
        }
        if (typeof MutationObserver !== 'undefined') {
            this._cursorMutationObserver = new MutationObserver((): void => this._refreshCursorScale());
        }
        this.listeners.push(addListener(window, 'resize', this._refreshCursorScale, this));
        for (const id of ['stream', 'videoCanvas']) {
            const sink = document.getElementById(id);
            if (!sink) continue;
            if (this._cursorResizeObserver) this._cursorResizeObserver.observe(sink);
            if (this._cursorMutationObserver) {
                this._cursorMutationObserver.observe(sink, {
                    attributes: true, attributeFilter: ['width', 'height', 'style'],
                });
            }
            this.listeners.push(addListener(sink, 'resize', this._refreshCursorScale, this));
            this.listeners.push(addListener(sink, 'loadedmetadata', this._refreshCursorScale, this));
        }
        this._refreshCursorScale();
    }

    /**
     * Sets the density the core streams this page at, or null to derive it
     * from the page's own; the window math and cursor follow it.
     * @param density Stream pixels per CSS pixel.
     */
    setStreamDensity(density: number | null): void {
        const value = (density !== null && Number.isFinite(density) && density > 0) ? density : null;
        if (this._streamDensity === value) return;
        this._streamDensity = value;
        this._windowMath();
        this._refreshCursorScale();
    }

    /**
     * Server pixels per CSS pixel, by whichever mapping absolute coordinates use.
     *
     * A relative delta covers the same ground as the absolute coordinates it
     * stands in for, so it carries the same scale. Scaling it by the device
     * pixel ratio alone leaves a pointer-locked flick short (or long) by the
     * stream box ratio in every mode that maps through the box.
     *
     * Measuring the box reads layout, so the answer is held for the rest of the
     * frame: the trackpad path is not coalesced, and every touch event of a
     * drag would otherwise force its own reflow.
     */
    _pointerScale(): { x: number; y: number; } {
        if (this._pointerScaleFrame) {
            return this._pointerScaleFrame;
        }
        const box = this._streamBox();
        const scale = box
            ? { x: box.scaleX, y: box.scaleY }
            : { x: this._inputDpr(), y: this._inputDpr() };
        if (typeof window.requestAnimationFrame === 'function') {
            this._pointerScaleFrame = scale;
            window.requestAnimationFrame((): void => { this._pointerScaleFrame = null; });
        }
        return scale;
    }

    /**
     * Quantize a relative motion to whole server pixels, carrying the remainder.
     *
     * Rounding each event on its own discards a fraction of a pixel every time,
     * and a stream of sub-pixel deltas — what any client whose scale is not a
     * whole number produces — turns that into a systematic sensitivity error
     * whose size depends on how fast the pointer is moving, and into drift on
     * motion that should cancel out. A carry that ever went non-finite would
     * stay that way and put `NaN` on the wire, so it restarts from zero.
     */
    _quantizeRelative(x: number, y: number): number[] {
        this._relCarryX += x;
        this._relCarryY += y;
        if (!Number.isFinite(this._relCarryX) || !Number.isFinite(this._relCarryY)) {
            this._relCarryX = 0;
            this._relCarryY = 0;
            return [0, 0];
        }
        const outX = Math.round(this._relCarryX);
        const outY = Math.round(this._relCarryY);
        this._relCarryX -= outX;
        this._relCarryY -= outY;
        return [outX, outY];
    }

    /** Scale a CSS-pixel relative motion onto the wire's server pixels. */
    _relativeToServer(cssX: number, cssY: number): number[] {
        const scale = this._pointerScale();
        return this._quantizeRelative(cssX * scale.x, cssY * scale.y);
    }

    /** Maps a touch point into `this.x`/`this.y` and moves the page-drawn cursor to it. */
    _calculateTouchCoordinates(touchPoint: PointerPosition): void {
        this._noteScreenAnchor(touchPoint);
        this._updateCursorPosition(touchPoint.clientX, touchPoint.clientY);
        this._latestMouseX = touchPoint.clientX;
        this._latestMouseY = touchPoint.clientY;
        const dpr_for_input_coords = this._inputDpr();
        let canvas = elementByTag('videoCanvas', 'canvas');
        let videoEle = elementByTag('stream', 'video');

        if (this._applySinkCoordinates(touchPoint.clientX, touchPoint.clientY, canvas, videoEle,
                                       touchPoint.screenX, touchPoint.screenY)) {
            // Mapped through the sink; this.x/this.y are set.
        } else {
            if (!this.m) this._windowMath();
            if (this.m) {
                const rx = this._clientToServerX(touchPoint.clientX) * dpr_for_input_coords;
                const ry = this._clientToServerY(touchPoint.clientY) * dpr_for_input_coords;
                if (!this._mapToLayout(rx, ry,
                        this.m.mouseMultiX * dpr_for_input_coords,
                        this.m.mouseMultiY * dpr_for_input_coords,
                        touchPoint.screenX, touchPoint.screenY)) {
                    this.x = _streamPixel(rx, this.m.mouseMultiX * dpr_for_input_coords);
                    this.y = _streamPixel(ry, this.m.mouseMultiY * dpr_for_input_coords);
                    this._holdToDisplay();
                }
            } else {
                this.x = Math.round(touchPoint.clientX * dpr_for_input_coords);
                this.y = Math.round(touchPoint.clientY * dpr_for_input_coords);
            }
        }
    }

    /**
     * Sends the button mask after flushing pending motion; under lock and in
     * trackpad mode as a zero delta, since `this.x`/`this.y` hold deltas in the
     * one and nothing in the other.
     */
    _sendMouseState(): void {
        this._flushCoalescedMouseMove();
        if (this._isStreamLocked() || this._trackpadMode) {
            this._sendPointer([ "m2", 0, 0, this.buttonMask, 0 ], false);
            return;
        }
        this._sendPointer([ "m", this.x, this.y, this.buttonMask, 0 ], false);
    }

    /** Switches trackpad emulation, clearing touch state and any held button. */
    setTrackpadMode(enabled: boolean): void {
        const newMode = !!enabled;
        if (this._trackpadMode === newMode) {
            return;
        }

        console.log(`Input: Trackpad mode ${newMode ? 'enabled' : 'disabled'}.`);
        // A held button is let go in the coordinates of the mode it was pressed in.
        this._resetPointerState();
        this._trackpadMode = newMode;
        if (newMode) {
            this._startPointerEcho();
        } else {
            this._stopPointerEcho();
        }

        if (this._trackpadMode) {
            this.element.style.setProperty('cursor', 'none', 'important');
            this.element.style.cursor = 'default';
        } else if (this.use_browser_cursors) {
            this.cursorDiv.style.display = 'none';
            this._updateBrowserCursor();
        } else {
            this.element.style.setProperty('cursor', 'none', 'important');
            this.cursorDiv.style.display = 'none';
        }
    }

    /**
     * Switches one-finger scrolling in direct touch: a drag scrolls as two
     * fingers do (`_handleTouchEvent`) instead of holding the left button.
     * Trackpad mode is left as it is. A session with a touchscreen scrolls by
     * one finger as it is, and with this on leaves the gestures to the page.
     * Clears touch state and any held button.
     * @param enabled
     */
    setTouchScrollMode(enabled: boolean): void {
        const newMode = !!enabled;
        if (this._touchScrollMode === newMode) return;
        this._touchScrollMode = newMode;
        this._resetPointerState();
    }

    /**
     * The transport connected again: a trackpad page asks the new connection
     * for the pointer echo, since the last one's ended with it, and another
     * forgets where the other machine had the pointer.
     */
    resumePointerEcho(): void {
        if (this._trackpadMode) this._startPointerEcho();
        else this._takePointerBack();
    }

    /**
     * @param windows Whether the server streams a Windows desktop.
     */
    setServerWindows(windows: boolean): void {
        this._serverWindows = windows;
    }

    /**
     * @param own Whether the server presses the numeric pad's own keys, as its
     *     `keypad_keys` says; without it they arrive as the main keys.
     */
    setKeypadKeys(own: boolean): void {
        this._keypadKeys = own;
    }

    /**
     * The transport connected again: a page that still holds pointer lock on
     * the stream asks the new connection to composite the cursor again (`p,1`,
     * `SET_NATIVE_CURSOR_RENDERING,1`). The lock hid the page's own cursor, and
     * a server behind the new connection (a restart, a resize that replaced the
     * capture) starts without the request the lock sent, so the locked pointer
     * would move with no cursor drawn at all.
     */
    resumePointerLock(): void {
        if (!this._isStreamLocked()) return;
        this.send("p,1");
        if (!this._serverWindows) this.send("SET_NATIVE_CURSOR_RENDERING,1");
    }

    /**
     * Asks the server to echo the pointer, which trackpad mode draws the
     * cursor from (`onPointerEcho`), and has it composited into the video
     * instead when no echo comes within `POINTER_ECHO_WAIT_MS`. A toggle and a
     * reconnect in the same task ask once.
     */
    _startPointerEcho(): void {
        this._echo = null;
        this._echoDeltas = [];
        this._placeEchoCursor();
        if (this._echoAsking) return;
        this._echoAsking = true;
        queueMicrotask((): void => {
            this._echoAsking = false;
            if (!this._trackpadMode) return;
            this.send('_pointer_echo,1');
            clearTimeout(this._echoTimer);
            this._echoTimer = setTimeout((): void => {
                this._echoTimer = null;
                if (this._trackpadMode && !this._echo) this._compositeCursor();
            }, POINTER_ECHO_WAIT_MS);
            if (!this._cursorImageBitmap && this._cursorBase64Data) {
                this._loadCursorBitmap(this._cursorBase64Data).then((loaded: boolean): void => {
                    if (loaded && this._trackpadMode) this._drawAndScaleCursor();
                }, (): void => {});
            }
        });
    }

    /** Leaves trackpad mode's echo, and the compositing that stood in for it. */
    _stopPointerEcho(): void {
        clearTimeout(this._echoTimer);
        this._echoTimer = null;
        this._echo = null;
        this._echoDeltas = [];
        this.send('_pointer_echo,0');
        if (this._echoComposited) {
            this._echoComposited = false;
            this.send('SET_NATIVE_CURSOR_RENDERING,0');
        }
    }

    /** Has the server composite the cursor, for a session that sends no echo. */
    _compositeCursor(): void {
        this._echoComposited = true;
        this._echoDeltas = [];
        this.send('SET_NATIVE_CURSOR_RENDERING,1');
        this._placeEchoCursor();
    }

    /**
     * Takes a pointer echo: the system action
     * `pointer,<display>,<x>,<y>,<scale>,<seq>`, the position in that
     * display's server pixels, the physical pixels a relative one moves it
     * there, and the last pointer message of this page the position includes;
     * or `pointer,none` from a session that cannot say where its pointer is.
     * @param action
     */
    onPointerEcho(action: string): void {
        if (!this._trackpadMode) return;
        const fields = action.split(',');
        if (fields[1] === 'none') {
            clearTimeout(this._echoTimer);
            this._echoTimer = null;
            this._compositeCursor();
            return;
        }
        const [x, y, scale, seq] = fields.slice(2, 6).map(Number);
        if (fields.length < 6 || ![x, y, scale, seq].every(Number.isFinite)) return;
        clearTimeout(this._echoTimer);
        this._echoTimer = null;
        if (this._echoComposited) {
            this._echoComposited = false;
            this.send('SET_NATIVE_CURSOR_RENDERING,0');
        }
        this._echo = { display: fields[1], x, y, scale: scale > 0 ? scale : 1, seq,
                       maxX: Infinity, maxY: Infinity };
        this._echoDeltas = this._echoDeltas.filter((delta: EchoDelta): boolean => delta[0] > seq);
        this._placeEchoCursor();
    }

    /**
     * Takes where another machine moved its pointer itself, as by a hand on its
     * mouse: the system action `machine_pointer,<x>,<y>`, in server pixels, or
     * `machine_pointer,none` once a page moved it again. The page draws it there
     * in place of its own, until it moves its own (`_sendPointer`); a button and
     * the wheel leave it there. A page that only watches draws it once it is
     * given the input (`attach_context`). A trackpad page has it from the echo,
     * and under pointer lock it is in the video.
     * @param action
     */
    onMachinePointer(action: string): void {
        const [x, y] = action.split(',').slice(1).map(Number);
        if (this._trackpadMode || this._isStreamLocked() || ![x, y].every(Number.isFinite)) {
            this._takePointerBack();
            return;
        }
        this._echo = { display: this.displayId, x, y, scale: 1, seq: 0, maxX: Infinity, maxY: Infinity };
        void this._showCursor();
    }

    /** Shows the page's own pointer again where the other machine's stood in for it. */
    _takePointerBack(): void {
        if (this._trackpadMode || !this._echo) return;
        this._echo = null;
        void this._showCursor();
    }

    /**
     * One delta past the echo, in the echo's display: scaled as the echo says
     * and held inside the display after it, as the session holds its pointer
     * after each move. The server follows the same steps to tell whether an
     * echo would move the drawn cursor at all (`PointerEcho` in
     * `crates/selkies/src/input/pointer.rs`).
     */
    _echoStep(x: number, y: number, dx: number, dy: number): number[] {
        const echo = this._echo!;
        return [Math.min(Math.max(x + dx * echo.scale, 0), echo.maxX),
                Math.min(Math.max(y + dy * echo.scale, 0), echo.maxY)];
    }

    /**
     * Draws trackpad mode's cursor at the last echo moved on by the deltas
     * sent past it (`_echoStep`), and hides it while no echo has come, while
     * the echo names another display (whose page draws it), and while the
     * server composites it. Outside that mode it is where another machine has
     * the pointer (`onMachinePointer`).
     */
    _placeEchoCursor(): void {
        const echo = this._echo;
        const box = (echo && !this._echoComposited && this.inputAttached &&
                     this._cursorImageBitmap && echo.display === this.displayId) ? this._streamBox() : null;
        if (!box || !(box.scaleX > 0) || !(box.scaleY > 0)) {
            if (this.cursorDiv.style.display !== 'none') this.cursorDiv.style.display = 'none';
            return;
        }
        echo!.maxX = Math.max(0, box.width * box.scaleX - 1);
        echo!.maxY = Math.max(0, box.height * box.scaleY - 1);
        let x = echo!.x;
        let y = echo!.y;
        for (const [, dx, dy] of this._echoDeltas) [x, y] = this._echoStep(x, y, dx, dy);
        if (this.cursorDiv.style.display !== 'block') this.cursorDiv.style.display = 'block';
        this._updateCursorPosition(box.left + x / box.scaleX, box.top + y / box.scaleY);
    }

    /**
     * Applies the raw pointer motion setting. A lock the stream already holds
     * is re-requested with the new option, which switches the running lock in
     * place on engines that allow it rather than deferring the change to the
     * next lock; an engine that refuses the option falls back the way a first
     * request does.
     * @param enabled
     */
    setRawPointerMotion(enabled: boolean): void {
        const want = !!enabled;
        if (Input.rawPointerMotion === want) return;
        Input.rawPointerMotion = want;
        console.log(`Input: Raw pointer motion ${want ? 'enabled' : 'disabled'}.`);
        if (typeof document === 'undefined' || !this._isStreamLocked()) return;
        const locked = document.pointerLockElement;
        const again = (): void => {
            if (document.pointerLockElement === locked) this._requestPointerLock(locked!, (): void => {}, (): void => {});
        };
        this._requestPointerLock(locked!, again, (err: Error): void => {
            console.warn('Input: pointer lock did not take the raw motion change:', err);
        });
    }

    /** Whether the client keeps its own chords rather than passing them on. */
    setShortcutsEnabled(enabled: boolean): void {
        this.shortcutsEnabled = !!enabled;
    }

    /**
     * Applies the Command-as-Control setting. Any Control this swapped in is
     * released first, so the change cannot leave one held.
     * @param enabled
     */
    setMacCmdAsCtrl(enabled: boolean): void {
        const want = !!enabled;
        if (Input.macCmdAsCtrl === want) return;
        Input.macCmdAsCtrl = want;
        console.log(`Input: macOS Command sent as ${want ? 'Control' : 'Super'}.`);
        for (const command of ['MetaLeft', 'MetaRight']) {
            if (this._keyDownList[command] === KeyTable.XK_Control_L) {
                this._sendKeyEvent(KeyTable.XK_Control_L, command, false);
            }
        }
    }

    /**
     * Applies the Control-click-as-right-click setting. A press already sent as
     * the secondary button still ends as one.
     * @param enabled
     */
    setMacCtrlClickAsRightClick(enabled: boolean): void {
        const want = !!enabled;
        if (Input.macCtrlClickAsRightClick === want) return;
        Input.macCtrlClickAsRightClick = want;
        console.log(`Input: macOS Control-click sent as ${want ? 'a right click' : 'Control and a left click'}.`);
    }

    /**
     * Applies the keys-only setting to the overlay at once, so it holds for
     * the next key without a reattach. Turned on, it abandons a composition
     * under way in the overlay first (`_abandonOverlayComposition`).
     * @param enabled
     */
    setKeysOnly(enabled: boolean): void {
        const want = !!enabled;
        if (Input.keysOnly === want) return;
        Input.keysOnly = want;
        console.log(`Input: keyboard taken as ${want ? 'keys only' : 'keys and composed text'}.`);
        if (want) this._abandonOverlayComposition();
        this._applyKeysOnly();
    }

    /**
     * Applies the `ime_preedit` setting at once. A composition under way in
     * the overlay moves with it: its preedit is taken back from where it was
     * shown and shown where the setting now says.
     * @param enabled Whether the preedit is shown on the page.
     */
    setPreeditOnPage(enabled: boolean): void {
        const want = !!enabled;
        if (Input.preeditOnPage === want) return;
        const moving = this.isComposing && !this._assistComposing && !this._suppressDeadComposition;
        const preedit = this.compositionString;
        if (moving) this._updateCompositionText("");
        Input.preeditOnPage = want;
        console.log(`Input: input method preedit shown ${want ? 'on the page' : 'in the remote program'}.`);
        if (moving) this._updateCompositionText(preedit);
    }

    /**
     * Ends a composition under way in the overlay as a cancel: the preedit
     * streamed so far is erased and the state lowered. A field made read-only
     * mid-composition may never be sent its `compositionend`, and the keys
     * after it would then be taken for the input method's and dropped. An end
     * that does arrive finds nothing composing and does nothing. A composition
     * in the assist field is left alone, that field staying editable.
     */
    _abandonOverlayComposition(): void {
        if (!this.isComposing || this._assistComposing) return;
        this._updateCompositionText("");
        this.isComposing = false;
        this.compositionString = "";
        this._pendingChord = null;
        this._clearCompositionHostSoon();
    }

    /**
     * Makes the overlay read-only while the keyboard is keys only (`keysOnly`),
     * and editable otherwise. Gecko on Linux composes no dead key in a
     * read-only field, nor says which accent it was, so there the field stays
     * editable with its input method turned off by style, which leaves Gecko
     * the dead keys alone.
     */
    _applyKeysOnly(): void {
        const byStyle = browser.isFirefox() && browser.isLinux() && !/Android/.test(navigator.userAgent);
        this.element.toggleAttribute('readonly', Input.keysOnly && !byStyle);
        if (byStyle) this.element.style.setProperty('ime-mode', Input.keysOnly ? 'disabled' : 'auto');
    }

    /**
     * Applies the Option-as-Alt setting. Any Option key currently held is
     * released first and cleared from `_altKeysymByCode` so toggling live
     * cannot leave `Mode_switch`, `Meta_L`, or `Alt_L`/`Alt_R` stuck.
     * @param enabled
     */
    setMacOptionAsAlt(enabled: boolean): void {
        const want = !!enabled;
        if (Input.macOptionAsAlt === want) return;
        Input.macOptionAsAlt = want;
        console.log(`Input: macOS Option sent as ${want ? 'Alt' : 'level shift'}.`);
        for (const option of ['AltLeft', 'AltRight']) {
            const held = this._keyDownList[option];
            if (held) {
                this._sendKeyEvent(held, option, false);
            }
            this._altKeysymByCode.delete(option);
        }
        this._suppressDeadComposition = false;
        this._suppressDeadCompositionArmedAt = 0;
    }

    /** Switches between the CSS cursor and the page-drawn cursor canvas. */
    async setUseBrowserCursors(enabled: boolean): Promise<void> {
        const newMode = !!enabled;
        if (this.use_browser_cursors === newMode) {
            return;
        }
        console.log(`Input: Use browser cursors ${newMode ? 'enabled' : 'disabled'}.`);
        this.use_browser_cursors = newMode;
        if (this._trackpadMode) {
            this.element.style.setProperty('cursor', 'none', 'important');
        } else {
            await this._showCursor();
        }
    }

    /**
     * Direct touch: a tap clicks at the touch point, a drag beyond the tap
     * threshold holds the left button from where the finger landed, so it takes
     * hold of what was touched, a long press right-clicks, two fingers
     * scroll or pinch with the pointer between them (`_twoFingerMove`), and a
     * third finger releases everything. A drag that more fingers join ends
     * where its own finger is (`_endTouchDrag`), not at the page's pointer
     * position, which already follows the finger that just landed. Under
     * `setTouchScrollMode` a drag scrolls instead: the
     * pointer goes once to where the finger landed, for the scroll to reach
     * the window there, and the finger's travel runs through the two-finger
     * scroll with both points on it, which can never read as a pinch. A finger
     * a two-finger gesture left on the glass scrolls from where it is rather
     * than from where it landed. The finger that scrolls owns the gesture
     * (`_activeTouchIdentifier`) as a dragging one does, `_twoFinger` set
     * telling the two apart, so its lift clicks nothing. A stylus is left to
     * the pen pointer path, which presses at contact and carries the barrel
     * button: iPadOS reports an Apple Pencil as pen pointer events and as
     * touches whose `touchType` is `stylus`, and taking both would click
     * twice. In trackpad mode the pen pointer
     * path sends nothing, so there the stylus is a finger on the trackpad.
     *
     * A session with a touchscreen takes the fingers themselves
     * (`_handleContacts`), short of either mode the user turned on: trackpad
     * mode, or one-finger scrolling, under which the gestures above stay the
     * page's.
     */
    _handleTouchEvent(event: TouchEvent): void {
        if (event.type === 'touchstart' || event.touches.length < 2) this._releaseZoomControl();
        if (this._trackpadMode) {
            this._handleTrackpadEvent(event);
            return;
        }
        if (this._targetHasClass(event.target, WHITELIST_CLASS)) return;
        if (_stylusTouches(event.changedTouches)) {
            if (this.element.contains(nodeOr(event.target))) event.preventDefault();
            return;
        }
        if (!this._guac_markEvent(event)) return;
        if (this.touch && !this._touchScrollMode) {
            this._handleContacts(event);
            return;
        }
        const type = event.type;
        // When the finger moved, not when the handler runs: a main thread busy decoding the
        // stream runs a lift's handler late, which would time a quick tap past a tap's length
        const now = event.timeStamp;
        let preventDefault = false;
        let activeTouchMoved = false;
        const TAP_THRESHOLD_DISTANCE_SQ_LOGICAL = this._TAP_THRESHOLD_DISTANCE_SQ;

        if (type === 'touchstart') {
            this._forgetLiftedTouches(this._activeTouches, event);
            if (this._activeTouches.size === 0) {
                this._gestureFingers = 0;
                this._gestureLost = false;
                this._gestureTouches = 0;
            }
            if (!this.use_browser_cursors) {
                this.cursorDiv.style.display = 'block';
            }
            for (let i = 0; i < event.changedTouches.length; i++) {
                const touch = event.changedTouches[i];
                if (!this._activeTouches.has(touch.identifier)) {
                    this._activeTouches.set(touch.identifier, {
                        startX: touch.clientX, startY: touch.clientY,
                        currentX: touch.clientX, currentY: touch.clientY,
                        startTime: now, identifier: touch.identifier,
                        longPressCompleted: false
                    });
                    this._gestureTouches++;
                    if (i === 0) {
                        this._calculateTouchCoordinates(touch);
                    }
                }
            }
            const touchCount = this._activeTouches.size;
            this._gestureFingers = Math.max(this._gestureFingers, touchCount);
            if (touchCount > 1) {
                for (const shared of this._activeTouches.values()) shared.shared = true;
            }
            if (touchCount === 1 && !this._isTwoFingerGesture) {
                preventDefault = true;
                const [singleTouchID] = this._activeTouches.keys();
                const touchData = this._activeTouches.get(singleTouchID)!;
                const currentTouchPoint = { clientX: touchData.currentX, clientY: touchData.currentY };
                this._calculateTouchCoordinates(currentTouchPoint);
                if (touchData && !touchData.longPressCompleted) {
                    this._armLongPress(singleTouchID, now);
                }
            } else {
                if (this._longPressTimer) { clearTimeout(this._longPressTimer); this._longPressTimer = null; }
                if (touchCount === 2) {
                    if (!this.use_browser_cursors) {
                        this.cursorDiv.style.visibility = 'hidden';
                    }
                    const dragging = this._activeTouchIdentifier === null ? undefined
                        : this._activeTouches.get(this._activeTouchIdentifier);
                    if ((this.buttonMask & 1) === 1 && dragging) {
                        this._joinedDrag = { id: dragging.identifier, clientX: dragging.currentX, clientY: dragging.currentY };
                    } else {
                        // A mouse holds the button, not a finger: the scroll or zoom must not carry it.
                        this.buttonMask &= ~1;
                    }
                    this._activeTouchIdentifier = null;
                    this._isTwoFingerGesture = true;
                    const [a, b] = this._activeTouches.values();
                    this._twoFingerStart(a.currentX, a.currentY, b.currentX, b.currentY, true);
                    preventDefault = true;
                } else if (touchCount > 2) {
                    if (this._isTwoFingerGesture) this._isTwoFingerGesture = false;
                    this._endTouchDrag();
                    this._activeTouchIdentifier = null;
                }
                if (touchCount !== 1) { this._longPressTouchIdentifier = null; }
            }
        } else if (type === 'touchmove') {
            for (let i = 0; i < event.changedTouches.length; i++) {
                const touch = event.changedTouches[i];
                const touchData = this._activeTouches.get(touch.identifier);
                if (touchData) {
                    touchData.currentX = touch.clientX; touchData.currentY = touch.clientY;
                    if (this._longPressTimer && touch.identifier === this._longPressTouchIdentifier) {
                        const dx = touchData.currentX - touchData.startX;
                        const dy = touchData.currentY - touchData.startY;
                        const distSq = dx * dx + dy * dy;
                        if (distSq >= LONG_PRESS_MAX_MOVEMENT_SQ) {
                            clearTimeout(this._longPressTimer); this._longPressTimer = null;
                        }
                    }
                }
            }
        }
        if (this._gestureLost && this._activeTouches.size > 0) {
            preventDefault = true;
        } else if (this._isTwoFingerGesture && this._activeTouches.size === 2) {
            preventDefault = true;
            const [a, b] = this._activeTouches.values();
            this._twoFingerMove(a.currentX, a.currentY, b.currentX, b.currentY);
        } else if (this._activeTouches.size === 1) {
            const [singleTouchID] = this._activeTouches.keys();
            const touchData = this._activeTouches.get(singleTouchID)!;
            if (this._activeTouchIdentifier === singleTouchID) {
                if (this._twoFinger) {
                    this._twoFingerMove(touchData.currentX, touchData.currentY, touchData.currentX, touchData.currentY);
                } else {
                    this._calculateTouchCoordinates({ clientX: touchData.currentX, clientY: touchData.currentY }); this._sendMouseState();
                }
                activeTouchMoved = true; preventDefault = true;
            } else if (this._activeTouchIdentifier === null && this._gestureFingers > 1 && !this._touchScrollMode) {
                // The finger a pinch, a scroll or a multi-finger tap leaves behind is that gesture's to the end
                preventDefault = true;
            } else if (this._activeTouchIdentifier === null && !touchData.longPressCompleted) {
                const dx = touchData.currentX - touchData.startX;
                const dy = touchData.currentY - touchData.startY;
                const distSq = dx * dx + dy * dy;
                if (distSq >= TAP_THRESHOLD_DISTANCE_SQ_LOGICAL) {
                    if (this._longPressTimer && singleTouchID === this._longPressTouchIdentifier) { clearTimeout(this._longPressTimer); this._longPressTimer = null; }
                    this._activeTouchIdentifier = singleTouchID;
                    if (this._touchScrollMode) {
                        const x = touchData.shared ? touchData.currentX : touchData.startX;
                        const y = touchData.shared ? touchData.currentY : touchData.startY;
                        this._calculateTouchCoordinates({ clientX: x, clientY: y }); this._sendMouseState();
                        this._twoFingerStart(x, y, x, y);
                        this._twoFingerMove(touchData.currentX, touchData.currentY, touchData.currentX, touchData.currentY);
                    } else {
                        this._twoFinger = null;
                        this._calculateTouchCoordinates({ clientX: touchData.startX, clientY: touchData.startY });
                        this.buttonMask |= 1; this._sendMouseState();
                        this._calculateTouchCoordinates({ clientX: touchData.currentX, clientY: touchData.currentY });
                        this._sendMouseState();
                    }
                    activeTouchMoved = true; preventDefault = true;
                } else { preventDefault = true; }
            }
        }
        if (this._activeTouchIdentifier !== null && !activeTouchMoved && this._activeTouches.size > 0) {
             preventDefault = true;
        } else if (type === 'touchend' || type === 'touchcancel') {
            const endedTouches = event.changedTouches;
            const canceled = type === 'touchcancel';
            let swipeDetected = false;
            for (let i = 0; i < endedTouches.length; i++) {
                const endedTouch = endedTouches[i];
                const identifier = endedTouch.identifier;
                const startData = this._activeTouches.get(identifier);
                if (!startData) continue;
                if (canceled && this._palmCanceled(identifier)) {
                    preventDefault = true; continue;
                }
                if (canceled && (this._gestureFingers === 1 || identifier === this._activeTouchIdentifier ||
                                  identifier === this._longPressTouchIdentifier)) {
                    this._gestureLost = true;
                }
                if (this._longPressTimer && identifier === this._longPressTouchIdentifier) {
                    clearTimeout(this._longPressTimer); this._longPressTimer = null;
                }
                if (startData.longPressCompleted) {
                    this._activeTouches.delete(identifier);
                    if (identifier === this._longPressTouchIdentifier) this._longPressTouchIdentifier = null;
                    preventDefault = true; continue;
                }
                // A canceled touch did not lift where the browser last reports it: an edge swipe it took
                // ends at the edge. What the page saw last is where the finger was.
                if (!canceled) { startData.currentX = endedTouch.clientX; startData.currentY = endedTouch.clientY; }
                const lastSeen = { clientX: startData.currentX, clientY: startData.currentY };
                if (identifier === this._joinedDrag?.id) this._endTouchDrag();
                const duration = now - startData.startTime;
                const deltaX = startData.currentX - startData.startX;
                const deltaY = startData.currentY - startData.startY;
                const deltaDistSq = deltaX * deltaX + deltaY * deltaY;
                if (this._isTwoFingerGesture) {
                    // Two-finger scrolling is handled above.
                } else if (!swipeDetected && !canceled && this._gestureFingers === 1 && !this._gestureLost &&
                           this._activeTouchIdentifier === null && this._activeTouches.size === 1 && this._activeTouches.has(identifier)) {
                    // A lone finger lifted where it touched, short of the long press, is a tap however
                    // long it rested, as on a phone's or a tablet's own controls. A finger that ever
                    // shared the gesture with another never taps (`_gestureFingers`), nor a canceled one
                    if (duration < LONG_PRESS_MS && deltaDistSq < TAP_THRESHOLD_DISTANCE_SQ_LOGICAL) {
                        this._calculateTouchCoordinates(endedTouch); this.buttonMask |= 1; this._sendMouseState(); preventDefault = true;
                        setTimeout((): void => { this.buttonMask &= ~1; this._sendMouseState(); }, 10);
                    } else if (identifier === this._longPressTouchIdentifier && now - this._longPressSince >= LONG_PRESS_MS &&
                               deltaDistSq < LONG_PRESS_MAX_MOVEMENT_SQ) {
                        this._calculateTouchCoordinates(endedTouch); this._longPressClick(); preventDefault = true;
                    }
                } else if (!swipeDetected && identifier === this._activeTouchIdentifier) {
                    if (this._twoFinger) {
                        this._twoFinger = null;
                    } else {
                        this._calculateTouchCoordinates(lastSeen); this.buttonMask &= ~1; this._sendMouseState();
                    }
                    this._activeTouchIdentifier = null; preventDefault = true;
                }
                this._activeTouches.delete(identifier);
                if (identifier === this._longPressTouchIdentifier) this._longPressTouchIdentifier = null;
            }
            if (!swipeDetected) {
                const remainingTouchCount = this._activeTouches.size;
                if (this._isTwoFingerGesture && remainingTouchCount < 2) {
                    if (!this._trackpadMode && !this.use_browser_cursors) {
                        this.cursorDiv.style.visibility = 'visible';
                    }
                    this._isTwoFingerGesture = false;
                    this._twoFinger = null;
                }
                if (remainingTouchCount === 0) {
                    this._activeTouchIdentifier = null; this._isTwoFingerGesture = false;
                    this._twoFinger = null;
                    if (this._longPressTimer) { clearTimeout(this._longPressTimer); this._longPressTimer = null; }
                    this._longPressTouchIdentifier = null;
                }
                if (remainingTouchCount > 0 && this._longPressTouchIdentifier && !this._activeTouches.has(this._longPressTouchIdentifier)) {
                    if (this._longPressTimer) clearTimeout(this._longPressTimer);
                    this._longPressTimer = null; this._longPressTouchIdentifier = null;
                }
                if (remainingTouchCount === 1 && this._joinedDrag !== null) {
                    this._activeTouchIdentifier = this._joinedDrag.id;
                    this._joinedDrag = null;
                } else if (remainingTouchCount === 1 && this._gestureFingers === 1 && !this._gestureLost) {
                    const [newSingleTouchID] = this._activeTouches.keys();
                    if (this._longPressTouchIdentifier !== newSingleTouchID) {
                        if (this._longPressTimer) clearTimeout(this._longPressTimer);
                        this._longPressTimer = null; this._longPressTouchIdentifier = null;
                        const newTouchData = this._activeTouches.get(newSingleTouchID);
                        if (newTouchData && !newTouchData.longPressCompleted) {
                            const pseudoTouch = { clientX: newTouchData.currentX, clientY: newTouchData.currentY, identifier: newSingleTouchID };
                            this._calculateTouchCoordinates(pseudoTouch);
                            this._armLongPress(newSingleTouchID, newTouchData.startTime);
                        }
                    }
                } else {
                     if (this._longPressTimer) clearTimeout(this._longPressTimer);
                     this._longPressTimer = null; this._longPressTouchIdentifier = null;
                }
            }
        }
        if (preventDefault && this.element.contains(nodeOr(event.target))) {
            event.preventDefault();
        }
    }

    /**
     * Direct touch on a session with a touchscreen: each finger is a contact
     * where it is, and the session makes the gestures of them, with no pointer
     * and no button of the page's.
     */
    _handleContacts(event: TouchEvent): void {
        const { type } = event;
        const down = type === 'touchstart';
        if (down) this._forgetLiftedTouches(this._fingers, event);
        let changed = false;
        for (const touch of event.changedTouches) {
            if (!down && !this._fingers.has(touch.identifier)) continue;
            changed = true;
            if (down || type === 'touchmove') {
                this._calculateTouchCoordinates(touch);
                this._fingers.set(touch.identifier, [this.x, this.y]);
            } else {
                this._fingers.delete(touch.identifier);
            }
        }
        if (changed) this._sendFingers(type === 'touchmove', type === 'touchcancel');
        if (this.element.contains(nodeOr(event.target))) event.preventDefault();
    }

    /**
     * Sends every finger that is down (`tc`), and again every
     * `FINGERS_REPEAT_MS` while they rest: the session lifts what is no longer
     * named, so none stays down behind a message that never arrived.
     * @param motion Whether fingers only moved.
     * @param canceled Whether the fingers gone since the last message were
     *     taken away rather than lifted, which taps nothing.
     */
    _sendFingers(motion: boolean, canceled: boolean): void {
        if (this._fingersTimer !== null) clearTimeout(this._fingersTimer);
        this._fingersTimer = null;
        const fingers = Array.from(this._fingers, ([id, [x, y]]: [number, [number, number]]): number[] => [id, x, y]).flat();
        if (!this.use_browser_cursors) this.cursorDiv.style.visibility = fingers.length > 0 ? 'hidden' : 'visible';
        this._flushCoalescedMouseMove();
        this._sendPointer([ "tc", canceled ? 1 : 0, ...fingers ], motion);
        if (fingers.length > 0) {
            this._fingersTimer = setTimeout((): void => this._sendFingers(false, false), FINGERS_REPEAT_MS);
        }
    }

    /** Takes every finger that is down as a contact away; one still on the glass is a new one once it lands again. */
    _cancelFingers(): void {
        if (this._fingers.size === 0) return;
        this._fingers.clear();
        this._sendFingers(false, true);
    }

    /**
     * Treats the touch `identifier`, which the browser canceled, as one that never landed, where
     * it is one of the only two touches of the gesture, canceled before the two did anything and
     * while no drag is held: a palm the system rejects arrives as a touch and its cancel, and the
     * finger beside it taps or long-presses as if alone, timed from its own landing, with the
     * pointer back on it. A gesture that had other fingers keeps its rule that none of them clicks,
     * and a held drag is released as any other canceled one is.
     * @param identifier The touch the browser canceled.
     * @returns Whether it was taken for a palm; any other cancel is the caller's.
     */
    _palmCanceled(identifier: number): boolean {
        if (this._gestureTouches !== 2 || this._activeTouches.size !== 2 || this._joinedDrag !== null) return false;
        if (this._twoFinger && this._twoFinger.kind !== null) return false;
        for (const t of this._activeTouches.values()) {
            const dx = t.currentX - t.startX;
            const dy = t.currentY - t.startY;
            if (dx * dx + dy * dy >= this._TAP_THRESHOLD_DISTANCE_SQ) return false;
        }
        this._activeTouches.delete(identifier);
        const [[id, rest]] = this._activeTouches;
        rest.shared = false;
        this._gestureFingers = 1;
        this._isTwoFingerGesture = false;
        this._twoFinger = null;
        if (!this.use_browser_cursors) this.cursorDiv.style.visibility = 'visible';
        this._calculateTouchCoordinates({ clientX: rest.currentX, clientY: rest.currentY });
        if (!rest.longPressCompleted) this._armLongPress(id, rest.startTime);
        return true;
    }

    /**
     * Arms the long press of the lone touch `identifier`, resting since `since` (an event
     * timestamp), to right-click at the pointer's current position `LONG_PRESS_MS` after `since`:
     * a finger left alone by a palm the browser canceled has been resting since it landed.
     *
     * The timer only knows the page's clock. A main thread busy past it runs the timer late, and
     * the browser hands the page a lift made meanwhile only once the thread is free again, after
     * the timer, so a quick tap would right-click. So the timer runs to `LONG_PRESS_SETTLE_MS`
     * short of the long press, then waits out that last stretch, again as often as the wait runs
     * more than `LONG_PRESS_SETTLE_MS` late: the thread is free for a while before the right
     * click, and handles a lift still on its way first. A wait that runs on time right-clicks if
     * the finger is still down; a lift handled first decides from its own timestamp
     * (`_handleTouchEvent`).
     */
    _armLongPress(identifier: number, since: number): void {
        const x = this.x;
        const y = this.y;
        this._longPressTouchIdentifier = identifier;
        this._longPressSince = since;
        const wait = (ms: number, settling: boolean): void => {
            const due = performance.now() + ms;
            this._longPressTimer = setTimeout((): void => {
                this._longPressTimer = null;
                if (!settling || performance.now() - due > LONG_PRESS_SETTLE_MS) {
                    wait(LONG_PRESS_SETTLE_MS, true);
                    return;
                }
                const touchData = this._activeTouches.get(identifier);
                if (!touchData || touchData.longPressCompleted || this._longPressTouchIdentifier !== identifier ||
                    this._activeTouches.size !== 1 || this._isTwoFingerGesture || this._activeTouchIdentifier !== null ||
                    this._gestureFingers > 1 || this._gestureLost) return;
                const dx = touchData.currentX - touchData.startX;
                const dy = touchData.currentY - touchData.startY;
                if (dx * dx + dy * dy >= LONG_PRESS_MAX_MOVEMENT_SQ) return;
                touchData.longPressCompleted = true;
                this.x = x;
                this.y = y;
                this._longPressClick();
            }, ms);
        };
        if (this._longPressTimer) clearTimeout(this._longPressTimer);
        wait(Math.max(0, LONG_PRESS_MS - LONG_PRESS_SETTLE_MS - Math.max(0, performance.now() - since)), false);
    }

    /** Clicks the right button at the pointer, the long press of a touch. */
    _longPressClick(): void {
        this.buttonMask |= (1 << 2);
        this._sendMouseState();
        setTimeout((): void => {
            if ((this.buttonMask & (1 << 2)) !== 0) {
                this.buttonMask &= ~(1 << 2);
                this._sendMouseState();
            }
        }, 50);
    }

    /**
     * Releases a direct-touch drag that more fingers joined, where the drag
     * last held the pointer: the page's pointer position has since followed
     * the finger that landed. Such a drag stays held (`_joinedDrag`) until the
     * fingers become a scroll or a pinch, which moves the pointer between
     * them, or its own finger lifts, so a finger brushing the glass mid-drag
     * neither drops what the drag carries nor restarts it; a third finger ends
     * it at once.
     */
    _endTouchDrag(): void {
        let at = this._joinedDrag;
        this._joinedDrag = null;
        if (!at && this._activeTouchIdentifier !== null) {
            const dragging = this._activeTouches.get(this._activeTouchIdentifier);
            if (dragging) at = { id: dragging.identifier, clientX: dragging.currentX, clientY: dragging.currentY };
        }
        if (!at || (this.buttonMask & 1) !== 1) return;
        this._calculateTouchCoordinates(at);
        this.buttonMask &= ~1;
        this._sendMouseState();
    }

    /**
     * Starts a two-finger gesture at two touch points, in client coordinates.
     * @param place Whether the pointer goes between the fingers once the gesture is a scroll or a pinch.
     */
    _twoFingerStart(ax: number, ay: number, bx: number, by: number, place = false): void {
        const x = (ax + bx) / 2;
        const y = (ay + by) / 2;
        const span = Math.hypot(ax - bx, ay - by);
        this._twoFinger = { x, y, x0: x, y0: y, span, span0: span,
                            kind: null, place, rail: null, accX: 0, accY: 0, zoom: 0 };
    }

    /**
     * Moves the two-finger gesture to new touch points. Once the fingers have
     * moved `TWO_FINGER_SLOP_PX` the gesture is a pinch if their spacing
     * changed more than their midpoint traveled, and a scroll otherwise, until
     * they lift.
     *
     * A scroll turns the midpoint's travel into wheel notches at
     * `TOUCH_SCROLL_NOTCH_PX` each, carrying the fraction of a notch forward,
     * so a slow scroll goes as far as a fast one and neither depends on how
     * often the digitizer reports. It keeps to an axis it is mostly along
     * (twice the other), as a touchpad's scroll rails do, so the drift of a
     * vertical scroll never scrolls sideways; a diagonal one moves both. The
     * content follows the fingers: up scrolls down, left scrolls right.
     *
     * A pinch is Ctrl+wheel (`_sendZoomNotches`), one notch per
     * `PINCH_NOTCH_RATIO` of change in the spacing, the fraction carried.
     *
     * On a touchscreen the pointer goes between the fingers as the gesture
     * becomes one, since the desktop scrolls or zooms whatever is under the
     * pointer: left where the last tap put it, the wheel would scroll another
     * window, or switch a browser's tabs over its tab strip. A trackpad's
     * gesture acts at its pointer, as a touchpad's does.
     */
    _twoFingerMove(ax: number, ay: number, bx: number, by: number): void {
        const g = this._twoFinger;
        if (!g) return;
        const x = (ax + bx) / 2;
        const y = (ay + by) / 2;
        const span = Math.hypot(ax - bx, ay - by);
        if (g.kind === null) {
            const panX = Math.abs(x - g.x0);
            const panY = Math.abs(y - g.y0);
            const pan = Math.hypot(panX, panY);
            const spread = Math.abs(span - g.span0);
            if (Math.max(pan, spread) < TWO_FINGER_SLOP_PX) return;
            if (spread > pan) {
                g.kind = 'pinch';
            } else {
                g.kind = 'scroll';
                g.rail = panY >= 2 * panX ? 'y' : (panX >= 2 * panY ? 'x' : 'xy');
            }
            if (g.place) {
                this._endTouchDrag();
                this._calculateTouchCoordinates({ clientX: x, clientY: y });
                this._sendMouseState();
            }
        }
        if (g.kind === 'pinch') {
            if (g.span > 0 && span > 0) g.zoom += Math.log(span / g.span) / Math.log(PINCH_NOTCH_RATIO);
            g.span = span;
            const notches = Math.trunc(g.zoom);
            g.zoom -= notches;
            this._sendZoomNotches(notches);
            return;
        }
        if (g.rail !== 'x') g.accY += g.y - y;
        if (g.rail !== 'y') g.accX += g.x - x;
        g.x = x;
        g.y = y;
        g.accY = this._drainScrollNotches(g.accY, true);
        g.accX = this._drainScrollNotches(g.accX, false);
    }

    /**
     * Sends the whole notches of a scroll carry, in CSS pixels of finger
     * travel, and returns the travel left over; positive is down or right.
     * @param carry
     * @param vertical
     * @returns
     */
    _drainScrollNotches(carry: number, vertical: boolean): number {
        let notches = Math.trunc(carry / TOUCH_SCROLL_NOTCH_PX);
        if (notches === 0) return carry;
        const rest = carry - notches * TOUCH_SCROLL_NOTCH_PX;
        const forward = notches > 0;
        notches = Math.abs(notches);
        while (notches > 0) {
            const burst = Math.min(notches, this._scrollMagnitude);
            if (vertical) this._triggerMouseWheel(forward ? 'down' : 'up', burst);
            else this._triggerHorizontalMouseWheel(forward ? 'right' : 'left', burst);
            notches -= burst;
        }
        return rest;
    }

    /**
     * Sends zoom notches the way a desktop application reads a pinch, as
     * Ctrl+wheel; positive zooms in. A pinch comes with no key of its own, so
     * unless the page already holds Control it presses one before the first
     * notch and holds it for the rest of the gesture.
     *
     * Holding it, rather than pressing and releasing it around each notch, is
     * what makes the notches zoom under mutter: it sends a Wayland client the
     * modifiers from a snapshot of its keyboard taken as it handles each key,
     * not from the key, so a Control released a millisecond after its notch is
     * often already up in the snapshot of its own press, and the client scrolls
     * the notch without it (`meta_wayland_keyboard_handle_event`). The Control
     * is an entry of `_keyDownList`, so the key heartbeat keeps it and the
     * reset on blur or a hidden page lets it go like any key. A key, a press or
     * a wheel event whose event says Control is up releases it first (a press
     * through `_releaseDesyncedModifiers`), and so do a touch and the end of
     * the steps (`_releaseZoomControl`).
     * @param notches Whole zoom steps, positive to zoom in (wheel up), negative to zoom out.
     */
    _sendZoomNotches(notches: number): void {
        if (notches === 0) return;
        const control = KeyTable.XK_Control_L;
        const ours = ZOOM_CONTROL_CODE in this._keyDownList;
        if (!ours && !this._keysymHeld(control, KeyTable.XK_Control_R)) {
            this._sendKeyEvent(control, ZOOM_CONTROL_CODE, true);
        }
        let left = Math.abs(notches);
        while (left > 0) {
            const burst = Math.min(left, this._scrollMagnitude);
            this._triggerMouseWheel(notches > 0 ? 'up' : 'down', burst);
            left -= burst;
        }
        if (ZOOM_CONTROL_CODE in this._keyDownList) {
            clearTimeout(this._zoomControlTimer);
            this._zoomControlTimer = setTimeout(() => this._releaseZoomControl(), ZOOM_CONTROL_IDLE_MS);
        }
    }

    /**
     * Lets go of the Control a pinch holds (`_sendZoomNotches`), if it holds
     * one; where the user holds a Control meanwhile, `_sendKeyEvent` only
     * forgets the pinch's, and the user's own release lets go. A touch that
     * leaves fewer than two fingers lets go, since what one finger does next
     * is no pinch, and so does text sent without a keydown (`_typeText`,
     * `_streamTextDiff`, `_flushPendingChord`), which no key handler sees.
     */
    _releaseZoomControl(): void {
        clearTimeout(this._zoomControlTimer);
        this._zoomControlTimer = undefined;
        this._sendKeyEvent(KeyTable.XK_Control_L, ZOOM_CONTROL_CODE, false);
    }

    /**
     * Sends a vertical scroll pulse. The server scrolls on each rising edge of
     * the scroll bit, so a held bit would coalesce rapid events; bits 3 and 4
     * are shared with the physical Back and Forward buttons, so the bit is
     * cleared in a baseline first, set for the rising edge, then the held
     * mask restored.
     * @param direction
     * @param magnitude Notches, at least 1.
     */
    _triggerMouseWheel(direction: 'up' | 'down', magnitude: number): void {
        magnitude = Math.max(1, Math.round(magnitude));
        const button = (direction === 'up') ? 4 : 3;
        const mask = 1 << button;

        const cleared = this.buttonMask & ~mask;
        const mtype = "m2";
        this._sendPointer([ mtype, 0, 0, cleared, magnitude ], false);
        this._sendPointer([ mtype, 0, 0, cleared | mask, magnitude ], false);
        this._sendPointer([ mtype, 0, 0, this.buttonMask, magnitude ], false);
    }

    /**
     * Sends a horizontal scroll pulse. Bits 6 and 7 are scroll-only, so
     * setting the bit always yields the rising edge and the release restores
     * the mask.
     * @param direction
     * @param magnitude Notches, at least 1.
     */
    _triggerHorizontalMouseWheel(direction: 'left' | 'right', magnitude: number): void {
        magnitude = Math.max(1, Math.round(magnitude));
        const button = (direction === 'left') ? 6 : 7;
        const mask = 1 << button;

        const mtype = "m2";
        this._sendPointer([ mtype, 0, 0, this.buttonMask | mask, magnitude ], false);
        this._sendPointer([ mtype, 0, 0, this.buttonMask, magnitude ], false);
    }

    /**
     * Drains the sampled vertical pixel deltas and classifies the device. A
     * mouse wheel emits clean integer multiples of a base notch quantum
     * (uniform notches, or 2x and 3x on a fast spin); a trackpad emits finely
     * varying deltas that share no quantum. Matching on multiples rather than
     * equality keeps fast, varying-magnitude spins classified as a wheel. Blink
     * on Linux reports a wheel in whole steps of its notch, a high-resolution
     * one's under `WHEEL_NOTCH_MIN_PX`, and a touchpad in fractions of a pixel
     * (`_isBlinkWheelStep`).
     * @returns
     */
    _isDiscreteWheel(): boolean {
        var vals = [];
        var raw = [];
        while (!this._queue.isEmpty()) {
            var v = this._queue.dequeue()!;
            if (v > 0) { raw.push(v); vals.push(Math.trunc(v)); }
        }
        if (vals.length < 2) { return true; }
        if (this._isLinuxBlink()) {
            if (raw.every((d: number): boolean => this._isBlinkWheelStep(d))) { return true; }
            if (raw.some((d: number): boolean => !Number.isInteger(d))) { return false; }
        }
        var quantum = Math.min.apply(null, vals);
        // A wheel notch is a large pixel jump; small pixel deltas are a trackpad.
        if (quantum < WHEEL_NOTCH_MIN_PX) { return false; }
        for (var i = 0; i < vals.length; i++) {
            var ratio = vals[i] / quantum;
            if (Math.abs(ratio - Math.round(ratio)) > 0.15) { return false; }
        }
        return true;
    }

    /**
     * The capital Caps Lock makes of a key that Blink on a Linux desktop
     * reports in lower case, or null. Blink's keydown leaves Caps Lock out
     * of the keys whose capital xkb makes by case conversion rather than
     * from the key's own levels: with Caps Lock on, the French e-acute key's
     * `key` is `é`, while its keypress and the text Chrome types are `É`
     * (Chrome 159). Gecko reports `É`, so the capital is what the remote
     * desktop gets from either engine.
     *
     * Shift with Caps Lock types lower case on Linux, so a Shifted key is
     * left as reported. So is a character whose capital does not convert
     * back to it, which is not one xkb converts: µ is typed as µ, never as
     * Greek Mu. A Ctrl, Alt, or Meta chord names a shortcut, not text, so
     * its key is left as reported; AltGr, which Blink on Linux reports as
     * `AltGraph` without Alt, still types the capital. ChromeOS is left
     * out: there the keydown already reports the capital under Caps Lock
     * (`É` for the French e-acute key and for AltGr+E on US International,
     * Chrome 158), so there is nothing to correct.
     */
    _capsLockCapital(event: KeyboardEvent): number | null {
        if (!this._isLinuxBlink() || /CrOS/.test(navigator.userAgent) || event.shiftKey ||
            event.ctrlKey || event.altKey || event.metaKey ||
            typeof event.getModifierState !== 'function' || !event.getModifierState('CapsLock')) {
            return null;
        }
        const key = KeyboardUtil.getKey(event);
        const upper = key.toUpperCase();
        const codepoint = upper.codePointAt(0);
        if ([...key].length !== 1 || [...upper].length !== 1 || upper === key ||
            upper.toLowerCase() !== key || codepoint === undefined) {
            return null;
        }
        return Keysyms.lookup(codepoint);
    }

    /** Whether the engine is Blink on a Linux desktop. */
    _isLinuxBlink(): boolean {
        return browser.isLinux() && !/Android/.test(navigator.userAgent) && !browser.isFirefox() && !browser.isSafari();
    }

    /**
     * Whether a pixel delta is a whole number of wheel steps from Blink on
     * Linux: a notch there is `BLINK_LINUX_NOTCH_PX`, a high-resolution wheel
     * reports it in steps of `BLINK_WHEEL_STEP_PX` or a multiple (15 px for a
     * wheel of eighth steps, 30 for one of quarters), and a touchpad's axis
     * unit is 12 px, which leaves its deltas fractions of a pixel. A step is
     * whole to within `BLINK_WHEEL_STEP_TOLERANCE`.
     * @param delta
     * @returns
     */
    _isBlinkWheelStep(delta: number): boolean {
        if (!this._isLinuxBlink()) return false;
        const steps = delta / BLINK_WHEEL_STEP_PX;
        const whole = Math.round(steps);
        return delta === 0 || (whole !== 0 && Math.abs(steps - whole) < BLINK_WHEEL_STEP_TOLERANCE);
    }

    /**
     * Whether a wheel event is one detent of a macOS mouse wheel. macOS
     * reports a wheel's turn in lines, as 16.16 fixed point, scaled by how
     * fast it spins: 0.1 of a line for a detent after a pause, up to ten for
     * one in a spin, and no two alike. Blink and WebKit hand that to the page
     * as pixels at 40 a line, so a detent is 4.0002 px or 380 and the deltas
     * share no quantum for `_isDiscreteWheel` to find; what marks one is the
     * fraction, a touchpad there scrolling in whole pixels at any page zoom.
     * Gecko hands it over as whole lines, 1 to 10 a detent, and divides a
     * touchpad's pixels by the page zoom, so a fraction there says nothing.
     * Under Shift the system turns the wheel sideways and rounds it to whole
     * lines, which Blink and WebKit report as a sideways multiple of
     * `MAC_WHEEL_LINE_PX` with no fraction left; a touchpad's scroll is not
     * turned, so only a sideways stroke of exactly that under Shift reads the
     * same. Either way each event is one report of the wheel, taken as one
     * notch whatever distance the system's acceleration gave it, a detent
     * being a notch everywhere else.
     * @param event
     * @returns
     */
    _isDetentWheel(event: WheelEvent): boolean {
        if (!browser.isMacDesktop()) return false;
        if (event.deltaMode !== 0) return event.deltaMode === 1;
        if (browser.isFirefox()) return false;
        if (!(Number.isInteger(event.deltaX) && Number.isInteger(event.deltaY))) return true;
        return event.shiftKey && event.deltaY === 0 && event.deltaX !== 0 &&
            event.deltaX % MAC_WHEEL_LINE_PX === 0;
    }

    /**
     * A WebKitGTK wheel's notches, signed as the deltas are, or null for any
     * other event. WebKitGTK reports a notch in pixels, the view's height (its
     * width, sideways) to the 2/3 power: 54 px in a 400 px tall view, 71 in a
     * 600 px one, 99 in a 1000 px one, so a short view's notch falls under
     * `WHEEL_NOTCH_MIN_PX` and reads as a touchpad's. It gives each notch a
     * legacy `wheelDelta` of 120, against the direction, so the pixels per
     * 120 are that step, whole as WebKit truncates it, and a fraction of 120
     * is a fraction of a notch. A touchpad's pixels per 120 are 2.5 (GTK 4
     * scales its travel by that) or 40 (GTK 3), as a synthetic precise
     * delta's are 40. Under Shift a notch turns sideways at the height's step.
     * @param event
     * @returns
     */
    _webKitGtkWheelNotches(event: WheelEvent): { x: number; y: number } | null {
        if (event.deltaMode !== 0 || !browser.isSafari() || !browser.isLinux()) return null;
        const steps = [window.innerHeight, window.innerWidth].map((size: number): number => Math.floor(Math.pow(size, 2 / 3)));
        const axis = (delta: number, wheelDelta: number | undefined): number | null => {
            if (!delta && !wheelDelta) return 0;
            if (!delta || !wheelDelta || Math.sign(delta) === Math.sign(wheelDelta)) return null;
            const notches = Math.abs(wheelDelta) / LEGACY_WHEEL_DELTA_PER_NOTCH;
            const perNotch = Math.abs(delta) / notches;
            return steps.some((step: number): boolean => step > 0 && Math.abs(perNotch - step) <= 1) ? Math.sign(delta) * notches : null;
        };
        const y = axis(event.deltaY, event.wheelDeltaY);
        const x = axis(event.deltaX, event.wheelDeltaX);
        if (x === null || y === null || (!x && !y)) return null;
        return { x, y };
    }

    /**
     * Adds notches a wheel reported as such, on both axes, to the fractional
     * carries, and emits the whole ones.
     * @param y Signed vertical notches, positive down.
     * @param x Signed horizontal notches, positive right.
     */
    _addWheelNotches(y: number, x: number): void {
        if (y) {
            const direction = (y < 0) ? 'up' : 'down';
            if (direction !== this._wheelDirY) { this._wheelAccumY = 0; this._wheelDirY = direction; }
            this._wheelAccumY += Math.abs(y);
            this._emitWheelY();
        }
        if (x) {
            const direction = (x < 0) ? 'left' : 'right';
            if (direction !== this._wheelDirX) { this._wheelAccumX = 0; this._wheelDirX = direction; }
            this._wheelAccumX += Math.abs(x);
            this._emitWheelX();
        }
    }

    /**
     * Forgets everything learned about the current scroll device: notch
     * quantums and classification samples. Called after a wheel-idle gap,
     * since the learned state only holds for the device that produced it. The
     * fractional-notch carries stay, a notch's worth of distance that has not
     * scrolled yet: a high-resolution wheel turned seven of a notch's eight
     * steps before a pause still scrolls that notch on the eighth. A turn the
     * other way drops them (`_addWheelNotches`, `_accumulateWheelY`).
     */
    _resetWheelLearning(): void {
        this._smallestDeltaY = 10000;
        this._smallestLineDeltaY = 10000;
        this._allowThreshold = true;
        this._wheelClassified = false;
        while (!this._queue.isEmpty()) { this._queue.dequeue(); }
        this._pinchCarry = 0;
    }

    /**
     * Wheel handler: ends the scroll session after an idle second, samples
     * pixel deltas for the device classifier, and emits every event's whole
     * notches as they accumulate, a trackpad's at its fixed notch size and a
     * discrete wheel's at its learned one. Line and page mode bypass the
     * classifier, being always a discrete wheel (trackpads report pixels).
     *
     * A wheel event reporting a Control no held key accounts for
     * (`_userHoldsKeysym`) is a touchpad pinch, which the engines deliver as
     * Ctrl+wheel, and goes to `_pinchWheel` instead. A macOS wheel's detent
     * bypasses the classifier too, as one notch (`_isDetentWheel`), and so do
     * a WebKitGTK wheel's notches, as many as it reports
     * (`_webKitGtkWheelNotches`).
     *
     * A wheel event without Control first ends a pinch's hold of it
     * (`_releaseZoomControl`), so a scroll right after a pinch stays a scroll.
     */
    _mouseWheelWrapper(event: WheelEvent): void {
        // One idle second is longer than any intra-gesture gap (momentum
        // tails included) and far shorter than a trackpad-to-mouse hand-over.
        const nowTs = performance.now();
        if (nowTs - this._lastWheelEventTs > 1000) {
            this._resetWheelLearning();
        }
        this._lastWheelEventTs = nowTs;
        if (!event.ctrlKey) this._releaseZoomControl();
        if (event.ctrlKey && !this._userHoldsKeysym(KeyTable.XK_Control_L, KeyTable.XK_Control_R)) {
            this._pinchWheel(event);
            event.preventDefault();
            return;
        }
        if (this._isDetentWheel(event)) {
            if (event.deltaY !== 0) this._triggerMouseWheel(event.deltaY < 0 ? 'up' : 'down', 1);
            if (event.deltaX !== 0) this._triggerHorizontalMouseWheel(event.deltaX < 0 ? 'left' : 'right', 1);
            event.preventDefault();
            return;
        }
        const notches = this._webKitGtkWheelNotches(event);
        if (notches) {
            this._addWheelNotches(notches.y, notches.x);
            event.preventDefault();
            return;
        }
        if (event.deltaMode !== 0) {
            this._mouseWheel(event);
            event.preventDefault();
            return;
        }
        if (Math.trunc(event.deltaY) !== 0 && this._queue.size() < 4) { this._queue.enqueue(Math.abs(event.deltaY)); }
        if (this._queue.size() == 4) {
            this._allowThreshold = !this._isDiscreteWheel();
            this._wheelClassified = true;
        }
        this._mouseWheel(event);
        event.preventDefault();
    }

    /**
     * Gecko's lines in a wheel notch: `WHEEL_LINES_PER_NOTCH`, doubled on GTK
     * and Windows, where its system scroll override is on by default.
     * @returns
     */
    _geckoLinesPerNotch(): number {
        return (browser.isLinux() || browser.isWindows()) ? 2 * WHEEL_LINES_PER_NOTCH : WHEEL_LINES_PER_NOTCH;
    }

    /**
     * Normalizes a vertical wheel delta to a fractional count of notches,
     * learning the per-notch quantum per delta mode (the smallest observed
     * jump) so mice, high-resolution mice, and line-mode wheels all resolve to
     * about one notch per detent. Trackpad pixel deltas measure pan distance,
     * not notches, so they take a fixed 100px notch like the horizontal axis
     * (the learned quantum would be the gesture's tiniest ramp-up sample);
     * the quantum keeps learning meanwhile for a wheel classified later in
     * the session. Blink's wheel steps on Linux count against its notch,
     * `BLINK_LINUX_NOTCH_PX`, unless the device was found to be a touchpad. A
     * fraction of a line is part of a high-resolution wheel's notch: it
     * teaches no quantum and counts against the learned one, or Gecko's notch
     * before there is one (`_geckoLinesPerNotch`).
     * @param deltaY
     * @param deltaMode
     * @returns
     */
    _wheelNotches(deltaY: number, deltaMode: number): number {
        // DOM_DELTA_LINE.
        if (deltaMode === 1) {
            const lines = Math.abs(deltaY);
            if (lines === 0) { return 0; }
            if (!Number.isInteger(lines)) {
                const learned = this._smallestLineDeltaY < 10000;
                return lines / (learned ? this._smallestLineDeltaY : this._geckoLinesPerNotch());
            }
            if (lines < this._smallestLineDeltaY) { this._smallestLineDeltaY = lines; }
            return lines / this._smallestLineDeltaY;
        }
        const magnitude = Math.abs(Math.trunc(deltaY));
        if (magnitude === 0) { return 0; }
        // DOM_DELTA_PAGE: at least one full notch per page.
        if (deltaMode === 2) {
            return Math.max(1, magnitude);
        }
        // DOM_DELTA_PIXEL
        if (magnitude < this._smallestDeltaY) { this._smallestDeltaY = magnitude; }
        if (this._isBlinkWheelStep(deltaY) && !(this._wheelClassified && this._allowThreshold)) {
            return Math.round(Math.abs(deltaY) / BLINK_WHEEL_STEP_PX) * BLINK_WHEEL_STEP_PX / BLINK_LINUX_NOTCH_PX;
        }
        if (this._allowThreshold) {
            return magnitude / 100;
        }
        return magnitude / this._smallestDeltaY;
    }

    /**
     * Normalizes a horizontal wheel delta to notches. The axis has no learned
     * quantum (trackpads dominate it): pixel mode uses a fixed 100px notch,
     * line and page modes one notch per unit.
     * @param deltaX
     * @param deltaMode
     * @returns
     */
    _wheelNotchesX(deltaX: number, deltaMode: number): number {
        const magnitude = Math.abs(deltaX);
        if (magnitude === 0) { return 0; }
        if (deltaMode !== 0) { return magnitude; }
        return magnitude / 100;
    }

    /** Adds one event's vertical delta to the fractional-notch carry; a direction change resets it so a remainder cannot swallow the first notch. */
    _accumulateWheelY(event: WheelEvent): void {
        if (event.deltaY === 0) { return; }
        const direction = (event.deltaY < 0) ? 'up' : 'down';
        if (direction !== this._wheelDirY) { this._wheelAccumY = 0; this._wheelDirY = direction; }
        this._wheelAccumY += this._wheelNotches(event.deltaY, event.deltaMode);
    }

    /** Horizontal counterpart of `_accumulateWheelY`. */
    _accumulateWheelX(event: WheelEvent): void {
        if (event.deltaX === 0) { return; }
        const direction = (event.deltaX < 0) ? 'left' : 'right';
        if (direction !== this._wheelDirX) { this._wheelAccumX = 0; this._wheelDirX = direction; }
        this._wheelAccumX += this._wheelNotchesX(event.deltaX, event.deltaMode);
    }

    /**
     * Drains whole accumulated notches into scroll pulses, carrying the
     * fraction forward. Emission is chunked to the per-message magnitude
     * bound, so an oversized flush never discards distance.
     */
    _emitWheelY(): void {
        let pulses = Math.floor(this._wheelAccumY);
        if (pulses < 1) { return; }
        this._wheelAccumY -= pulses;
        while (pulses > 0) {
            const burst = Math.min(pulses, this._scrollMagnitude);
            this._triggerMouseWheel(this._wheelDirY!, burst);
            pulses -= burst;
        }
    }

    /** Horizontal counterpart of `_emitWheelY`. */
    _emitWheelX(): void {
        let pulses = Math.floor(this._wheelAccumX);
        if (pulses < 1) { return; }
        this._wheelAccumX -= pulses;
        while (pulses > 0) {
            const burst = Math.min(pulses, this._scrollMagnitude);
            this._triggerHorizontalMouseWheel(this._wheelDirX!, burst);
            pulses -= burst;
        }
    }

    /**
     * A touchpad pinch, as Ctrl+wheel: Chromium reports each step as a pixel
     * `deltaY` of -100 ln(scale), taken at one notch per `PINCH_NOTCH_RATIO`
     * of scale with the fraction carried. A line or page delta, or a pixel
     * one past `PINCH_STEP_MAX_PX`, is a wheel turned under a Control the page
     * never saw go down, and zooms by the notches it scrolls.
     * @param event
     */
    _pinchWheel(event: WheelEvent): void {
        let notches: number;
        if (event.deltaMode === 0 && Math.abs(event.deltaY) < PINCH_STEP_MAX_PX) {
            this._pinchCarry += -event.deltaY / (100 * Math.log(PINCH_NOTCH_RATIO));
            notches = Math.trunc(this._pinchCarry);
            this._pinchCarry -= notches;
        } else {
            const magnitude = this._wheelNotches(event.deltaY, event.deltaMode);
            notches = -Math.sign(event.deltaY) * Math.max(1, Math.round(magnitude));
        }
        this._sendZoomNotches(notches);
    }

    /**
     * Sets whether the session takes a touchpad's scroll as it moves: the
     * display config's `finger_scroll`, a Wayland session's, which scrolls as
     * a finger does, and a Windows one's, whose wheel turns by fractions of a
     * notch. There a wheel classified as a touchpad sends its travel instead
     * of notches (`_isFingerScroll`); a wheel's notches, line and page deltas,
     * and X11 stay as they are.
     * @param enabled
     */
    setFingerScroll(enabled: boolean): void {
        const want = !!enabled;
        if (this.fingerScroll === want) return;
        if (!want) this._endFingerScroll();
        this.fingerScroll = want;
    }

    /**
     * Sets whether the session takes a pen as a pen: the display config's
     * `pen`, where the Wayland seat or the X server has a tablet. There a
     * pen's events go out as `pn` with its pressure, tilt, twist and eraser
     * (`_penFields`); elsewhere, and under pointer lock, a pen stays the mouse.
     * @param enabled
     */
    setPen(enabled: boolean): void {
        this.pen = !!enabled;
    }

    /**
     * Sets whether the session takes fingers as contacts of a touchscreen: the
     * display config's `touch`, a Windows desktop's. There direct touch sends
     * them (`_handleContacts`); elsewhere, and in the touch modes the user
     * turns on, it is the pointer.
     * @param enabled
     */
    setTouch(enabled: boolean): void {
        const want = !!enabled;
        if (this.touch === want) return;
        this._resetPointerState();
        this.touch = want;
    }

    /**
     * Sets whether the session's gamepad slots take a pad's motion: the
     * display config's `gamepad_motion`, while the page's gamepads are on.
     * There the device's motion drives the
     * slot of the on-screen touch gamepad's pad, which is announced with
     * motion (`js,c`'s `m`) once the device has reported any
     * (`_gamepadMotionSample`), so a device without sensors, or a permission
     * refused, announces none. iOS reports motion only once asked on a
     * gesture, with a prompt, so the first touch with that gamepad on the
     * screen asks: nothing else uses it.
     * @param enabled
     */
    setGamepadMotion(enabled: boolean): void {
        const want = !!enabled && typeof DeviceMotionEvent !== 'undefined';
        if (want === this.gamepadMotion) return;
        this.gamepadMotion = want;
        if (!want) {
            if (this._motionListener) window.removeEventListener('devicemotion', this._motionListener);
            this._motionListener = null;
            if (this._motionAsk) window.removeEventListener('touchend', this._motionAsk, true);
            this._motionAsk = null;
            return;
        }
        this._motionListener = this._gamepadMotionSample.bind(this);
        window.addEventListener('devicemotion', this._motionListener);
        const ask: unknown = Reflect.get(DeviceMotionEvent, 'requestPermission');
        if (typeof ask === 'function') {
            const gesture = (): void => {
                if (this._touchGamepadPosition() === null) return;
                window.removeEventListener('touchend', gesture, true);
                this._motionAsk = null;
                const asked: unknown = Reflect.apply(ask, DeviceMotionEvent, []);
                if (asked instanceof Promise) asked.catch((e: unknown) => console.warn('Device motion permission:', e));
            };
            this._motionAsk = gesture;
            window.addEventListener('touchend', gesture, true);
        }
    }

    /**
     * Sends one sample of the device's motion (`js,m`) for the slot the
     * touch gamepad's pad drives: acceleration including gravity in m/s² and
     * rotation in degrees a second, turned from the device's own axes into
     * the screen's as it is rotated, which are a held controller's (x right,
     * y up, z toward the player), and the sample time in microseconds. The
     * first sample announces the pad again, with motion.
     * @param event
     */
    _gamepadMotionSample(event: DeviceMotionEvent): void {
        const a = event.accelerationIncludingGravity, r = event.rotationRate;
        if (!a || !r || a.x === null || a.y === null || a.z === null ||
            r.alpha === null || r.beta === null || r.gamma === null) return;
        if (!this._motionSeen) {
            this._motionSeen = true;
            if (this.gamepadManager) this.gamepadManager.reannounce();
        }
        const position = this._touchGamepadPosition();
        const index = position === null ? null : this._gamepadIndex(position);
        if (index === null) return;
        const legacy: unknown = Reflect.get(window, 'orientation');
        const turned = screen.orientation ? screen.orientation.angle : typeof legacy === 'number' ? legacy : 0;
        const angle = turned * Math.PI / 180;
        const cos = Math.cos(angle), sin = Math.sin(angle);
        const turn = (x: number, y: number): [number, number] => [x * cos - y * sin, x * sin + y * cos];
        const [ax, ay] = turn(a.x, a.y), [gx, gy] = turn(r.beta, r.gamma);
        const fixed = (v: number, digits: number): string => (Math.round(v * 10 ** digits) / 10 ** digits).toString();
        const us = Math.round(event.timeStamp * 1000) % 4294967296;
        (this.sendMotion || this.send)(['js,m', index, fixed(ax, 4), fixed(ay, 4), fixed(a.z, 4),
                                        fixed(gx, 3), fixed(gy, 3), fixed(r.alpha, 3), us].join(','));
    }

    /** The slot position the touch gamepad's pad drives, or null. */
    _touchGamepadPosition(): number | null {
        if (!this.gamepadManager) return null;
        let pads: Array<Gamepad | null>;
        try {
            pads = navigator.getGamepads();
        } catch {
            return null;
        }
        const position = this.gamepadManager.drivers.findIndex((i: number | null): boolean =>
            i !== null && !!pads[i] && pads[i]!.id === TOUCH_GAMEPAD_ID);
        return position < 0 ? null : position;
    }

    /**
     * The fields a pen's event adds to its position on the wire: pressure
     * (0 to 1), tilt and twist in degrees, flags (1 contact, 2 eraser, 4 out
     * of range) and the barrel button; null where the session or the event
     * is not a pen's (`setPen`). The eraser is the end whose contact reports
     * as the eraser button (bit 5).
     * @param event
     * @param out The pen left the stream's range.
     * @returns
     */
    _penFields(event: ButtonMotionEvent, out: boolean = false): string | null {
        if (!this.pen || !('pointerType' in event) || event.pointerType !== 'pen' || this._isStreamLocked()) {
            return null;
        }
        const eraser = (event.buttons & 32) !== 0 || event.button === 5;
        const flags = (event.buttons & 33 ? 1 : 0) | (eraser ? 2 : 0) | (out ? 4 : 0);
        return [Math.round(event.pressure * 1e4) / 1e4, event.tiltX || 0, event.tiltY || 0,
                event.twist || 0, flags, event.buttons & 2 ? 1 : 0].join(',');
    }

    /** A pen leaving the stream is out of the tablet's range. */
    _handlePointerLeave(event: PointerEvent): void {
        const pen = this._penFields(event, true);
        if (pen === null) return;
        this._flushCoalescedMouseMove();
        this._sendPointer([ "pn", this.x, this.y, pen ], false);
    }

    /**
     * Sends a touchpad's scroll as the finger's travel in stream pixels,
     * `sf,<dx>,<dy>`, at Blink's pixels per axis unit (`_fingerAxisScale`),
     * and `sfe` once no wheel event has come for `FINGER_SCROLL_END_MS`, the
     * axis stop a finger's scroll ends with.
     * @param event
     */
    _fingerScroll(event: WheelEvent): void {
        const scale = this._pointerScale();
        const axis = this._fingerAxisScale(event);
        const dx = event.deltaX * scale.x * axis;
        const dy = event.deltaY * scale.y * axis;
        if (dx === 0 && dy === 0) return;
        this.send(`sf,${dx.toFixed(2)},${dy.toFixed(2)}`);
        const endMs = this._fingerEndMs(Math.hypot(event.deltaX * axis, event.deltaY * axis));
        clearTimeout(this._fingerScrollTimer);
        this._fingerScrollTimer = setTimeout((): void => this._endFingerScroll(), endMs);
    }

    /**
     * How long after an event of `travel` Blink page pixels its stroke ends unless another
     * comes: `FINGER_SCROLL_END_MS`, or `FLICK_END_MS` on Linux where the event moved at
     * `FLICK_SPEED_PX_PER_MS` or more since the one before it. A stroke that slows to a stop
     * ends late, so no toolkit flings a finger held still; one that stops while fast is a
     * finger lifted mid-motion. macOS and Windows hand the page the host's own momentum,
     * which ends slow, and a touch that cuts it short reads as a fast stop: there every stroke
     * ends late.
     * @param travel
     * @returns
     */
    _fingerEndMs(travel: number): number {
        const now = performance.now();
        const interval = this._fingerScrollTimer === null ? FLICK_INTERVAL_MIN_MS :
            Math.max(now - this._fingerScrollAt, FLICK_INTERVAL_MIN_MS);
        this._fingerScrollAt = now;
        const linux = browser.isLinux() && !/Android/.test(navigator.userAgent);
        return linux && travel / interval >= FLICK_SPEED_PX_PER_MS ? FLICK_END_MS : FINGER_SCROLL_END_MS;
    }

    /**
     * What a touchpad's pixels are multiplied by to be Blink's, which the
     * session reads at `FINGER_PX_PER_AXIS` to the axis unit, so it gets the
     * axis values the host had. On Linux, Gecko scrolls a unit
     * `GECKO_GTK_PX_PER_AXIS`, and WebKitGTK `WEBKIT_GTK4_PX_PER_AXIS` on GTK 4
     * or `WEBKIT_GTK3_PX_PER_AXIS` on GTK 3, told apart by its pixels per 120
     * of legacy delta: 2.5 or 40 (`_webKitGtkWheelNotches`). Elsewhere the
     * host has no axis to give back, and the pixels go as they are.
     * @param event
     * @returns
     */
    _fingerAxisScale(event: WheelEvent): number {
        if (!browser.isLinux() || /Android/.test(navigator.userAgent)) return 1;
        if (browser.isFirefox()) return FINGER_PX_PER_AXIS / GECKO_GTK_PX_PER_AXIS;
        if (!browser.isSafari()) return 1;
        const vertical = Math.abs(event.deltaY) >= Math.abs(event.deltaX);
        const legacy = Math.abs((vertical ? event.wheelDeltaY : event.wheelDeltaX) || 0);
        const perLegacyNotch = legacy ? Math.abs(vertical ? event.deltaY : event.deltaX) * 120 / legacy : 0;
        return FINGER_PX_PER_AXIS / (perLegacyNotch > 10 ? WEBKIT_GTK3_PX_PER_AXIS : WEBKIT_GTK4_PX_PER_AXIS);
    }

    /** Ends a touchpad's scroll still going, if one is. */
    _endFingerScroll(): void {
        if (this._fingerScrollTimer === null) return;
        clearTimeout(this._fingerScrollTimer);
        this._fingerScrollTimer = null;
        this.send('sfe');
    }

    /**
     * Whether a wheel event goes out as a finger's: pixel deltas, on a session
     * that takes one, from a device the detector calls a touchpad or, before
     * it has its samples, smaller than a notch's, so a wheel's first notches
     * stay notches. Blink on Linux tells them apart before that by the
     * fraction: a wheel's steps are whole (`_isBlinkWheelStep`), however small,
     * and a touchpad's pixels fractions, however large a flick's first ones
     * are. A stroke under way stays one until it pauses, whatever its
     * momentum reports.
     * @param event
     * @returns
     */
    _isFingerScroll(event: WheelEvent): boolean {
        if (!this.fingerScroll || event.deltaMode !== 0) return false;
        if (this._fingerScrollTimer !== null) return true;
        if (this._wheelClassified) return this._allowThreshold;
        if (this._isLinuxBlink()) {
            if (this._isBlinkWheelStep(event.deltaX) && this._isBlinkWheelStep(event.deltaY)) return false;
            if (!Number.isInteger(event.deltaX) || !Number.isInteger(event.deltaY)) return true;
        }
        return Math.abs(event.deltaX) < WHEEL_NOTCH_MIN_PX && Math.abs(event.deltaY) < WHEEL_NOTCH_MIN_PX;
    }

    /** Accumulates and emits both axes of one wheel event, or sends a touchpad's as a finger's. */
    _mouseWheel(event: WheelEvent): void {
        if (this._isFingerScroll(event)) {
            this._fingerScroll(event);
            return;
        }
        this._accumulateWheelY(event);
        this._emitWheelY();
        this._accumulateWheelX(event);
        this._emitWheelX();
    }

    /** Suppresses the native context menu over the stream. */
    _contextMenu(event: MouseEvent): void {
        if (this.element.contains(nodeOr(event.target))) {
            event.preventDefault();
        }
    }

    /**
     * The elements a stream pointer lock can be held on: the input overlay, and
     * the sinks a Ctrl-Shift-Click lands on where the overlay does not cover
     * them — either core's video element and the ws-core canvases.
     * @returns
     */
    _streamLockTargets(): Element[] {
        const targets = ['videoCanvas', 'videoWorkerCanvas', 'videoStream', 'stream']
            .map((id: string): HTMLElement | null => document.getElementById(id));
        targets.push(this.element);
        return targets.filter((el: HTMLElement | null): el is HTMLElement => el != null);
    }

    /**
     * Whether pointer lock is held on the stream. Answers the overlay and the
     * unlocked case without touching the DOM, since every mouse event asks.
     */
    _isStreamLocked(): boolean {
        const locked = document.pointerLockElement;
        if (locked == null) return false;
        if (locked === this.element) return true;
        return this._streamLockTargets().includes(locked);
    }

    /**
     * Pointer lock change: reports it to the server (`p`,
     * `SET_NATIVE_CURSOR_RENDERING`), resets the relative carry, and swaps the
     * page-drawn cursor for the server-composited one: hidden while locked.
     * Held keys stay held either way: the page keeps the keyboard across a
     * lock change and hears every keyup, so a key held through a locked drag
     * (W while the camera turns) is still down once the lock ends. A key
     * whose keyup is lost is the heartbeat's to release, and a fullscreen
     * transition releases its own (`_onFullscreenChange`).
     */
    _pointerLock(): void {
        this._relCarryX = 0;
        this._relCarryY = 0;
        if (this._isStreamLocked()) {
            this.send("p,1");
            if (this._serverWindows) {
                this.cursorDiv.style.visibility = 'visible';
            } else {
                this.send("SET_NATIVE_CURSOR_RENDERING,1");
                this.cursorDiv.style.visibility = 'hidden';
            }
        } else {
            this.send("p,0");
            this.send("SET_NATIVE_CURSOR_RENDERING,0");
            this.cursorDiv.style.visibility = 'visible';
        }
    }

    /**
     * Derives the client-to-frame mapping of the element (letterbox offset and
     * scale) into `this.m`, or null when it has no size. A preedit box shown
     * on the page is placed again, as the element it sits over may have moved.
     */
    _windowMath(): void {
        if (this._compositionBox) this._showCompositionBox(this.compositionString);
        this._pointerScaleFrame = null;
        const elementRect = this.element.getBoundingClientRect();
        const windowW = elementRect.width; const windowH = elementRect.height;
        const frameW = this.element.offsetWidth; const frameH = this.element.offsetHeight;
        if (windowW <= 0 || windowH <= 0 || frameW <= 0 || frameH <= 0) { this.m = null; return; }
        const multiX = windowW / frameW; const multiY = windowH / frameH;
        const multi = Math.min(multiX, multiY);
        const vpWidth = frameW * multi; const vpHeight = frameH * multi;
        const offsetX = (windowW - vpWidth) / 2.0; const offsetY = (windowH - vpHeight) / 2.0;
        const mouseMultiX = (vpWidth > 0) ? frameW / vpWidth : 1;
        const mouseMultiY = (vpHeight > 0) ? frameH / vpHeight : 1;
        this.m = {
            mouseMultiX, mouseMultiY, mouseOffsetX: offsetX, mouseOffsetY: offsetY,
            elementClientX: elementRect.left, elementClientY: elementRect.top,
            frameW, frameH,
        };
    }

    /** Frame-space X for a client X, unrounded so the device scale rounds once. */
    _clientToServerX(clientX: number): number {
        if (!this.m) return 0;
        const elementRelativeX = clientX - this.m.elementClientX;
        const viewportRelativeX = elementRelativeX - this.m.mouseOffsetX;
        return viewportRelativeX * this.m.mouseMultiX;
    }

    /** Frame-space Y for a client Y, unrounded so the device scale rounds once. */
    _clientToServerY(clientY: number): number {
        if (!this.m) return 0;
        const elementRelativeY = clientY - this.m.elementClientY;
        const viewportRelativeY = elementRelativeY - this.m.mouseOffsetY;
        return viewportRelativeY * this.m.mouseMultiY;
    }

    /**
     * Base64-encodes a gamepad name for the `js,c` message. The server
     * decodes it as Latin-1, so codepoints outside that range (localized
     * vendor names) are replaced rather than handed to `btoa`, which throws
     * on them.
     * @param id Gamepad id reported by the browser.
     * @returns Base64 of the Latin-1-safe name.
     */
    _encodeGamepadId(id: string): string {
        const safeId = String(id || 'Gamepad').replace(/[\u0100-\uffff]/g, '?');
        try {
            return btoa(safeId);
        } catch (e) {
            return btoa('Gamepad');
        }
    }

    /**
     * The zero-based server slot the pad at `position` among this client's
     * drives: its controller slot there, else (position 0, no slot assigned)
     * its player index; null where it holds no such slot, which every gamepad
     * send refuses, so no phantom slot is created.
     * @param [position=0]
     * @returns
     */
    _gamepadIndex(position: number = 0): number | null {
        const slots = this.controllerSlots;
        const index = slots ? slots[position] - 1 : (position === 0 ? this.playerIndex : null);
        return (Number.isInteger(index) && index! >= 0) ? index : null;
    }

    /**
     * The zero-based server slot browser pad `gp_num` drives, or null.
     * @param gp_num
     * @returns
     */
    _gamepadIndexOf(gp_num: number): number | null {
        const position = this.gamepadManager ? this.gamepadManager.drivenPosition(gp_num) : 0;
        return position < 0 ? null : this._gamepadIndex(position);
    }

    /** Creates the shared manager on the first pad; which pads drive the slots is its call (`_gamepadActive`). */
    _gamepadConnected(event: { gamepad: Gamepad; }): void {
        if (this._gamepadIndex() === null) return;
        if (!this.gamepadManager) {
            this.gamepadManager = new GamepadManager(event.gamepad, this._gamepadButton.bind(this), this._gamepadAxis.bind(this),
                this._gamepadHeartbeat.bind(this), this._gamepadActive.bind(this));
            this.gamepadManager.setSlotCount(this.controllerSlots ? this.controllerSlots.length : 1);
            this.gamepadManager.setRumbleEnabled(this.gamepadRumble);
        }
        if (this.ongamepadconnected !== null) { this.ongamepadconnected(event.gamepad.id); }
    }

    /**
     * Announces the pad that now drives the slot at `position` (`js,c`). The
     * slot drops what it held (`js,d`) first when another pad drove it, when
     * none drives it any more, or when the slot itself moved. The axis and
     * button counts are advisory: the server presents a fixed Xbox pad, and
     * Firefox's non-standard axis layout is normalized on the way. The touch
     * gamepad's pad is a pad with motion where the device reports it
     * (`setGamepadMotion`).
     * @param gamepad
     * @param switched
     * @param [position=0]
     */
    _gamepadActive(gamepad: Gamepad | null, switched: boolean, position: number = 0): void {
        const index = this._gamepadIndex(position);
        const announced = this._gamepadAnnounced[position];
        delete this._gamepadAnnounced[position];
        if (announced !== undefined && (switched || !gamepad || announced !== index)) {
            this.send("js,d," + announced);
        }
        if (!gamepad || index === null) return;
        const motion = this.gamepadMotion && this._motionSeen && gamepad.id === TOUCH_GAMEPAD_ID ? ",m" : "";
        this.send("js,c," + index + "," + this._encodeGamepadId(gamepad.id) + "," + gamepad.axes.length + "," + gamepad.buttons.length + motion);
        this._gamepadAnnounced[position] = index;
    }

    /** A pad gone: the slot is released only if that pad drove it. */
    _gamepadDisconnect(event: GamepadEvent): void {
        if (this.ongamepaddisconnected !== null) { this.ongamepaddisconnected(); }
        if (this.gamepadManager && event && event.gamepad) this.gamepadManager.padGone(event.gamepad.index);
    }

    /** Sends a button change (`js,b`) and mirrors it to the dashboard while the sidebar is open. */
    _gamepadButton(gp_num: number, btn_num: number, val: number): void {
        const server_gp_index = this._gamepadIndexOf(gp_num);
        if (server_gp_index === null) return;
        this.send("js,b," + server_gp_index + "," + btn_num + "," + val);
        if (this._isSidebarOpen) {
            window.postMessage({ type: 'gamepadButtonUpdate', gamepadIndex: server_gp_index, buttonIndex: btn_num, value: val }, window.location.origin);
        }
    }

    /**
     * Plays the rumble the server relays for a pad slot, on this client's
     * pads when the slot is the one they drive (`GamepadManager.rumble`); a
     * client holding several slots plays it on the pad driving that one.
     * @param slot Zero-based server slot.
     * @param strong Strong motor level, 0 to 1.
     * @param weak Weak motor level, 0 to 1.
     * @param durationMs How long to hold it.
     */
    rumble(slot: number, strong: number, weak: number, durationMs: number): void {
        if (!this.gamepadManager) return;
        const slots = this.controllerSlots;
        if (slots && slots.length > 1) {
            const pad = this.gamepadManager.drivers[slots.indexOf(slot + 1)];
            if (pad !== undefined && pad !== null) this.gamepadManager.rumble(strong, weak, durationMs, pad);
            return;
        }
        if (slot !== this._gamepadIndex()) return;
        this.gamepadManager.rumble(strong, weak, durationMs);
    }

    /**
     * Shows the color a game gives the light bar of a slot's controller
     * (`light,<slot>,<red>,<green>,<blue>`), on the on-screen touch gamepad
     * where its pad drives the slot: a slot has a light bar only while a pad
     * with motion drives it, and the browser sets none on a physical one.
     * @param slot Zero-based server slot.
     * @param color Red, green, and blue, 0 to 255; black for a light that is off.
     */
    gamepadLight(slot: number, color: number[]): void {
        const position = this._touchGamepadPosition();
        if (position === null || this._gamepadIndex(position) !== slot) return;
        window.postMessage({ type: 'TOUCH_GAMEPAD_LIGHT', payload: { color } }, window.location.origin);
    }

    /**
     * Turns rumble on this client's pads on or off (the dashboards' toggle,
     * persisted by the core as `gamepad_rumble`); off stops one playing.
     * @param on
     */
    setGamepadRumble(on: boolean): void {
        this.gamepadRumble = !!on;
        if (this.gamepadManager) this.gamepadManager.setRumbleEnabled(this.gamepadRumble);
    }

    /** Stops a rumble playing on this client's pads: its connection is gone. */
    stopRumble(): void {
        if (this.gamepadManager) this.gamepadManager.stopRumble();
    }

    /** Sends the held-pad heartbeat (`js,h`) on each slot a pad drives, the first outside a token that names several. */
    _gamepadHeartbeat(): void {
        const positions = this.gamepadManager ? this.gamepadManager.drivers.length : 1;
        for (let position = 0; position < positions; position++) {
            if (position > 0 && this.gamepadManager!.drivers[position] === null) continue;
            const server_gp_index = this._gamepadIndex(position);
            if (server_gp_index !== null) this.send("js,h," + server_gp_index);
        }
    }

    /** Sends an axis change (`js,a`); Firefox's non-standard layout reports the triggers on axes 4 and 5, sent as buttons 6 and 7. */
    _gamepadAxis(gp_num: number, axis_num: number, val: number): void {
        const server_gp_index = this._gamepadIndexOf(gp_num);
        if (server_gp_index === null) return;
        if (navigator.userAgent.toLowerCase().includes('firefox')) {
            if (axis_num === 4) {
                const buttonVal = (val + 1.0) / 2.0;
                this.send("js,b," + server_gp_index + ",6," + buttonVal);
                return;
            }
            if (axis_num === 5) {
                const buttonVal = (val + 1.0) / 2.0;
                this.send("js,b," + server_gp_index + ",7," + buttonVal);
                return;
            }
        }
        this.send("js,a," + server_gp_index + "," + axis_num + "," + val);
        if (this._isSidebarOpen) {
            window.postMessage({ type: 'gamepadAxisUpdate', gamepadIndex: server_gp_index, axisIndex: axis_num, value: val }, window.location.origin);
        }
    }

    /**
     * True when the active fullscreen element hosts the stream (the video
     * container, or the whole document through a dashboard's fullscreen
     * control); every such fullscreen must hold pointer lock.
     */
    _isStreamFullscreen(): boolean {
        const fsElement = document.fullscreenElement;
        return fsElement !== null && fsElement.contains(this.element);
    }

    /**
     * Take pointer lock on an element, asking for raw movement deltas.
     *
     * Locked motion is relayed as relative motion and injected verbatim — both
     * XTEST and the Wayland backend pass deltas through unaccelerated — so the
     * OS curve the engine applies to movementX/Y is what separates how far a
     * hand moved from how far the remote pointer went, and it grows with speed.
     * unadjustedMovement asks for the deltas before that curve, which is what
     * games and 3D applications expect from pointer lock. Platforms that cannot
     * deliver them — Linux and Android, on every engine — reject the option
     * with NotSupportedError, and the first refusal turns it off for the page.
     * macOS delivers them and is not asked unless the user or the operator says
     * so, since removing its curve leaves the pointer heavy and nothing here
     * replaces it (see `rawPointerMotion`).
     * `again` re-runs the request the way its caller would, so guarded callers
     * re-check their guards. Engines older than the promise-returning API
     * report failures through pointerlockerror instead.
     * @param element
     * @param again Re-runs the request after the option is turned off.
     * @param onFailure
     */
    _requestPointerLock(element: Element, again: () => void, onFailure: (err: Error) => void): void {
        if (this._serverWindows) return;
        const askRaw = Input._asksRawMotion();
        const lockPromise: Promise<void> | undefined = askRaw
            ? element.requestPointerLock({ unadjustedMovement: true })
            : element.requestPointerLock();
        if (lockPromise === undefined) return;
        lockPromise.catch((err: DOMException): void => {
            if (err && err.name === 'NotSupportedError' && askRaw) {
                Input._rawMotionRefused = true;
                again();
                return;
            }
            onFailure(err);
        });
    }

    /**
     * Acquires pointer lock for the fullscreen stream in gaming mode. The
     * attached input context decides, not the role: a viewer granted mouse and
     * keyboard access is a collaborator whose relative motion the server takes,
     * while a page holding no context -- a plain viewer, or a controller whose
     * input authority was handed away -- must not capture the pointer for
     * motion nothing would receive. Chrome rejects a request made while the
     * fullscreen transition is still settling (WrongDocumentError), so it
     * retries over a few short intervals. Gecko grants one then, and measures
     * the first locked movement from where its transition had yet to place the
     * viewport, so the request waits a frame at a time until the viewport sits
     * where fullscreen puts it (`_viewportSettled`).
     * @param [attempt] Refused requests so far.
     * @param [frames] Frames waited so far for the viewport.
     */
    _armPointerLock(attempt: number = 0, frames: number = 0): void {
        if (!this.inputAttached || !this.gamingMode || !this._isStreamFullscreen()) return;
        if (this._isStreamLocked()) return;
        if (frames < LOCK_SETTLE_FRAMES && !Input._viewportSettled()) {
            requestAnimationFrame((): void => this._armPointerLock(attempt, frames + 1));
            return;
        }
        this._requestPointerLock(this.element, (): void => this._armPointerLock(attempt, frames), (err: Error): void => {
            if (attempt < 5) {
                setTimeout((): void => this._armPointerLock(attempt + 1, frames), 60);
            } else {
                console.warn("Pointer lock failed on fullscreen:", err);
            }
        });
    }

    /**
     * Fullscreen change: arms pointer and keyboard lock for gaming mode, ends
     * gaming mode on exit, and releases every key on both sides since a
     * transition can eat keyups (Escape on exit, the Ctrl+Shift+F chord on
     * entry).
     */
    _onFullscreenChange(): void {
        if (this._isStreamFullscreen()) {
            if (this.inputAttached && this.gamingMode) {
                this._armPointerLock();
                this.requestKeyboardLock();
            }
        } else {
            this._fullscreenKeyboardLock = false;
            this._setGamingMode(false);
            if (this._isStreamLocked()) document.exitPointerLock();
        }
        this.send("kr");
        this.resetKeyboard();
    }

    /**
     * Hands the keyboard to the stream where a panel the menu hotkey folds has
     * it. The dashboard folds it some frames later, and a key typed until then
     * would go to a control on its way out rather than to the session.
     * @returns Whether such a panel had it.
     */
    _takeKeyboardFromFolding(): boolean {
        const held = this._targetHasClass(document.activeElement, FOLDS_ON_HOTKEY_CLASS);
        if (held) this.element.focus({ preventScroll: true });
        return held;
    }

    /**
     * True when the target or one of its ancestors carries the class.
     * @returns
     */
    _targetHasClass(target: EventTarget | null, className: string): boolean {
        let element: Element | null = isElement(target) ? target : null;
        while (element && element.classList) {
            if (element.classList.contains(className)) return true;
            element = element.parentElement;
        }
        return false;
    }

    /**
     * The page size in device pixels, rounded down to even.
     * @returns Width and height.
     */
    getWindowResolution(): number[] {
        const bodyWidth = document.body ? document.body.offsetWidth : window.innerWidth;
        const bodyHeight = document.body ? document.body.offsetHeight : window.innerHeight;
        const ratio = window.devicePixelRatio || 1;
        const offsetRatioWidth = bodyWidth * ratio;
        const offsetRatioHeight = bodyHeight * ratio;
        return [ Math.max(1, Number.parseInt(String(offsetRatioWidth - offsetRatioWidth % 2))), Math.max(1, Number.parseInt(String(offsetRatioHeight - offsetRatioHeight % 2))) ];
    }

    /** Re-derives the window math after a layout change. */
    resize(): void {
        this._windowMath();
    }

    /** True while the full input context is attached. */
    isInputAttached(): boolean {
        return this.inputAttached;
    }

    /**
     * Attaches the window and document listeners, and the input context
     * unless this is a viewer-only session. Any previously attached instance
     * is detached first: reconnect paths construct a fresh Input, whose
     * predecessor's listeners and gamepad poller would otherwise keep firing
     * alongside it. The overlay element takes focus, since browsers only run
     * IME composition on the focused editable element, unless the user is in
     * another field. Pads are adopted for every role, since a `#playerN` link
     * grants a gamepad without the rest of the input context.
     */
    attach(): void {
        if (Input._attachedInstance && Input._attachedInstance !== this) {
            try { Input._attachedInstance.detach(); } catch (e) { /* already torn down */ }
        }
        Input._attachedInstance = this;
        if (!this.cursorDiv.isConnected) document.body.appendChild(this.cursorDiv);
        this._mendCursor();
        this._watchCursorScale();
        this._applyKeysOnly();
        this._readLayoutKeys();
        this._focusCompositionHost();
        this.listeners.push(addListener(this.element, 'resize', this._windowMath, this));
        this.listeners.push(addListener(document, 'pointerlockchange', this._pointerLock, this));
        this.listeners.push(addListener(document, 'fullscreenchange', this._onFullscreenChange, this));
        this.listeners.push(addListener(window, 'resize', this._windowMath, this));
        this.listeners.push(addListener(window, 'resize', this._placeEchoCursor, this));
        this.listeners.push(addListener(window, 'gamepadconnected', this._gamepadConnected, this));
        this.listeners.push(addListener(window, 'gamepaddisconnected', this._gamepadDisconnect, this));
        this.listeners.push(addListener(window, 'message', this._handleVisibilityMessage, this));


        this.listeners.push(addListener(window, 'orientationchange', (): void => {
            setTimeout((): void => this._windowMath(), 200);
            setTimeout((): void => this._windowMath(), 500);
        }, this));

        if (!this.isSharedMode) {
            this.attach_context();
        } else {
            this._holdTouchAction();
            const preventDefaultHandler = (e: Event): void => e.preventDefault();
            this.listeners.push(addListener(this.element, 'touchstart', preventDefaultHandler, this));
            this.listeners.push(addListener(this.element, 'touchend', preventDefaultHandler, this));
            this.listeners.push(addListener(this.element, 'touchmove', preventDefaultHandler, this));
            this.listeners.push(addListener(this.element, 'touchcancel', preventDefaultHandler, this));
        }
        // After both branches: a #playerN viewer drives a gamepad and nothing
        // else, so it adopts pads on the same terms a controller does.
        this.resyncGamepads();
    }

    /**
     * Attaches the keyboard, pointer, touch, wheel, and composition listeners and shows the cursor.
     *
     * The touch listeners go on whatever the window advertises: desktop Chromium and Firefox leave
     * `ontouchstart` off the window and still deliver a touchscreen's touches, which the browser turns
     * into its own zoom and text selection where no listener cancels them. `touch-action: none` tells the
     * browser so before the first touch: a busy main thread runs the listener too late to cancel a pinch
     * the browser has already begun (`_holdTouchAction`).
     */
    attach_context(): void {
        if (this.inputAttached) return;
        // Set before the cursor and the locks below, which take it as the grant to hold the pointer.
        this.inputAttached = true;
        this._windowMath();
        this.element.style.setProperty('cursor', 'none', 'important');
        this._holdTouchAction();
        void this._showCursor();
        this.listeners_context.push(addListener(window, 'keydown', this._handleKeyDown, this, true));
        this.listeners_context.push(addListener(window, 'keypress', this._handleKeyPress, this, true));
        this.listeners_context.push(addListener(window, 'keyup', this._handleKeyUp, this, true));
        this.listeners_context.push(addListener(window, 'blur', this.releaseInput, this));
        this.listeners_context.push(addListener(document, 'visibilitychange', this._onVisibilityChange, this));
        this.listeners_context.push(addListener(window, 'pagehide', this.releaseInput, this));
        // A frozen background tab stops the heartbeat, so keys are released first.
        this.listeners_context.push(addListener(document, 'freeze', this.resetKeyboard, this));
        this.listeners_context.push(addListener(this.keyboardInputAssist, 'input', this._handleMobileInput, this));
        this.listeners_context.push(addListener(this.keyboardInputAssist, 'compositionstart', this._assistCompositionStart, this));
        this.listeners_context.push(addListener(this.keyboardInputAssist, 'compositionend', this._assistCompositionEnd, this));
        this.listeners_context.push(addListener(this.keyboardInputAssist, 'focus', this._assistFocusChange, this));
        this.listeners_context.push(addListener(this.keyboardInputAssist, 'blur', this._assistFocusChange, this));
        this.listeners_context.push(addListener(document, 'mousedown', this._handleOutsideClick, this, true));
        this.listeners_context.push(addListener(document, 'touchstart', this._handleOutsideClick, this, true));

        this.listeners_context.push(addListener(this.element, 'wheel', this._mouseWheelWrapper, this));
        this.listeners_context.push(addListener(this.element, 'contextmenu', this._contextMenu, this));

        const compositionTarget = this.element;
        this.listeners_context.push(addListener(compositionTarget, 'compositionstart', this._compositionStart, this));
        this.listeners_context.push(addListener(compositionTarget, 'compositionupdate', this._compositionUpdate, this));
        this.listeners_context.push(addListener(compositionTarget, 'compositionend', this._compositionEnd, this));
        this.listeners_context.push(addListener(this.element, 'textInput', this._handleTextInput, this));
        this.listeners_context.push(addListener(this.element, 'pointerdown', this._handlePointerDown, this));
        this.listeners_context.push(addListener(this.element, 'pointermove', this._handlePointerMove, this));
        this.listeners_context.push(addListener(this.element, 'pointerup', this._handlePointerUp, this));
        this.listeners_context.push(addListener(this.element, 'pointercancel', this._handlePointerUp, this));
        this.listeners_context.push(addListener(this.element, 'pointerleave', this._handlePointerLeave, this));

        this.listeners_context.push(addListener(this.element, 'touchstart', this._handleTouchEvent, this, false));
        this.listeners_context.push(addListener(this.element, 'touchend', this._handleTouchEvent, this, false));
        this.listeners_context.push(addListener(this.element, 'touchmove', this._handleTouchEvent, this, false));
        this.listeners_context.push(addListener(this.element, 'touchcancel', this._handleTouchEvent, this, false));
        this.listeners_context.push(addListener(this.element, 'mousedown', this._mouseButtonMovement, this));
        if ('onpointerrawupdate' in window) {
            this.listeners_context.push(addListener(window, 'pointerrawupdate', this._handleRawPointerUpdate, this));
            if (this._framed) {
                this.listeners_context.push(addListener(window, 'pointermove', this._checkRawPositions, this, true));
            }
        }
        this.listeners_context.push(addListener(window, 'mousemove', this._mouseButtonMovement, this));
        this.listeners_context.push(addListener(window, 'mouseup', this._mouseButtonMovement, this));

        if (this._isStreamFullscreen() && this.gamingMode) {
             this._armPointerLock();
             this.requestKeyboardLock();
        } else if (this._isStreamLocked()) {
             this._pointerLock();
        }
        this._windowMath();
        this._placeEchoCursor();
    }

    /**
     * Adopts pads the browser already exposes: gamepadconnected fires only on
     * physical connect (or first press), so a re-attach would otherwise leave
     * the pad dead until re-plugged. Public because a channel that opens after
     * attach must re-announce: the `js,c` it sent into a closed channel was
     * dropped, leaving the server no association to release when the peer goes.
     */
    resyncGamepads(): void {
        if (this.gamepadManager) {
            // The association was the dead channel's, and the server released it.
            this._gamepadAnnounced = {};
            this.gamepadManager.reannounce();
            return;
        }
        let pads: (Gamepad | null)[];
        try {
            pads = navigator.getGamepads ? Array.from(navigator.getGamepads()) : [];
        } catch (e) {
            return;
        }
        for (const pad of pads) {
            if (pad && pad.connected) {
                // One manager polls all pads and announces the one that drives the slot.
                this._gamepadConnected({ gamepad: pad });
                break;
            }
        }
    }

    /**
     * Removes every listener, the device's motion among them, and the gamepad
     * manager, then the input context, and takes the cursor canvas out of the page.
     */
    detach(): void {
        if (Input._attachedInstance === this) {
            Input._attachedInstance = null;
        }
        if (this._cursorResizeObserver) this._cursorResizeObserver.disconnect();
        if (this._cursorMutationObserver) this._cursorMutationObserver.disconnect();
        this._lastCursorDensity = null;
        removeListeners(this.listeners);
        this.listeners = [];
        if (this.gamepadManager) {
            this.gamepadManager.destroy();
            this.gamepadManager = null;
        }
        this._gamepadAnnounced = {};
        this.setGamepadMotion(false);
        this._watchScreenGeometry(false);
        this.detach_context();
        this._unwatchCursor?.();
        this._unwatchCursor = null;
        this.cursorDiv.remove();
    }

    /**
     * Holds the overlay at `touch-action: none`, for every page that cancels the touches on it: a busy
     * main thread runs a listener too late to cancel a pinch or a pan the browser has already begun.
     * The overlay's own inline value and priority are kept for `_releaseTouchAction`, since the page
     * that hands the overlay over may have set one. Holding it twice keeps the first.
     */
    _holdTouchAction(): void {
        if (this._touchActionBefore) return;
        const style = this.element.style;
        this._touchActionBefore = { value: style.getPropertyValue('touch-action'), priority: style.getPropertyPriority('touch-action') };
        style.setProperty('touch-action', 'none');
    }

    /** Puts back the overlay's own inline `touch-action`, where `_holdTouchAction` holds it. */
    _releaseTouchAction(): void {
        const before = this._touchActionBefore;
        if (!before) return;
        if (before.value) this.element.style.setProperty('touch-action', before.value, before.priority);
        else this.element.style.removeProperty('touch-action');
        this._touchActionBefore = null;
    }

    /**
     * Removes the input context listeners, releases every key and button, and
     * exits pointer lock. A composition under way is dropped without a key:
     * its end will not be heard, and the keys after a new attach would be
     * taken for the input method's.
     */
    detach_context(): void {
        this._stopKeyHeartbeat();
        removeListeners(this.listeners_context);
        this.listeners_context = [];
        this.element.style.cursor = 'auto';
        this._releaseTouchAction();
        this.cursorDiv.style.display = 'none';
        this._showCompositionBox("");
        this.isComposing = false;
        this.compositionString = "";
        this._pendingChord = null;
        this.send("kr");
        this.resetKeyboard();
        this._cancelFingers();
        this._activeTouches.clear();
        this._activeTouchIdentifier = null;
        this._joinedDrag = null;
        this._isTwoFingerGesture = false;
        clearTimeout(this._trackpadReleaseTimer);
        this._trackpadReleaseTimer = null;
        this._trackpadTouches.clear();
        this._trackpadGestureMode = null;
        // A queued move must not send after detach; the scheduled flush then no-ops.
        this._pendingMove = null;
        this._rawMotionSeen = false;
        this._rawPositions = this._framed ? null : true;
        this._rawEvents = [];
        this._frameEvents = [];
        this._frameSentTime = Number.NaN;
        this._endFingerScroll();
        this._relCarryX = 0;
        this._relCarryY = 0;
        if ((this.buttonMask & 1) === 1) {
             this.buttonMask &= ~1;
             this._sendMouseState();
        }
        this.inputAttached = false;
        this._exitPointerLock();
    }

    /** Releases a stream-held pointer lock, hiding the server-drawn pointer. */
    _exitPointerLock(): void {
        if (this._isStreamLocked()) {
            document.exitPointerLock();
            this.send("p,0");
            console.log("remote pointer visibility to: False");
        }
    }

    /**
     * Fullscreen with no lock, leaving the pointer and the keyboard to the
     * browser: the dashboard button and the Ctrl+Shift+F chord land here. The
     * whole document goes fullscreen, not the stream container: the dashboard
     * overlay is a body-level sibling, which container fullscreen would hide.
     */
    enterFullscreen(): void {
        if (document.fullscreenElement === null) {
            document.documentElement.requestFullscreen()
                .catch((err: unknown): void => console.error("Fullscreen request failed:", err));
        }
    }

    /**
     * Gaming mode on the Ctrl+Shift+X chord. Leaving it drops fullscreen,
     * which is what releases both locks through the fullscreenchange handler;
     * a mode left set without fullscreen (a refused request) is cleared
     * directly.
     */
    toggleGamingMode(): void {
        if (!this.gamingMode) {
            this.enterGamingMode();
            return;
        }
        if (document.fullscreenElement !== null) {
            document.exitFullscreen().catch((err: unknown): void => console.error("Fullscreen exit failed:", err));
        } else {
            this._setGamingMode(false);
        }
    }

    /**
     * Enters gaming mode: fullscreen that also holds the pointer and the
     * keyboard, so a game sees Escape, Alt+Tab, and raw motion instead of the
     * browser. A locked keyboard delivers a short Escape to the session, so
     * holding it is what leaves this mode.
     *
     * The pointer lock is asked for first, on the gesture that asked for the
     * mode, and fullscreen once the lock settled (`_lockOnGesture`): a
     * fullscreen request spends the gesture's transient activation, and
     * Chromium refuses a lock asked for without one, in fullscreen as well
     * (Edge on Windows on every entry); a lock taken first survives the
     * switch to fullscreen. Gecko goes the other way round: it grants a lock
     * in fullscreen without a gesture, and measures the first movement of a
     * lock taken before the switch from where the viewport was, so there the
     * fullscreenchange handler takes it once the viewport settled. That
     * handler also asks again wherever the first request did not take, and
     * arms the keyboard lock. A refused fullscreen takes the mode back down
     * with it: left set, the next transition from any source would arm the
     * locks. From a fullscreen the page holds already, an engine
     * without the Keyboard Lock API asks for the same element again with the
     * gaming options: by the Fullscreen spec that sets the element's keyboard
     * lock with no transition (Firefox 156 holds Escape after it); it comes
     * after the pointer lock request, since a fullscreen request consumes the
     * gesture's transient activation.
     */
    enterGamingMode(): void {
        this._setGamingMode(true);
        this._focusStream();
        if (document.fullscreenElement === null) {
            const enter = (): void => {
                if (!this.gamingMode || document.fullscreenElement !== null) return;
                document.documentElement.requestFullscreen(this._gamingFullscreenOptions())
                    .catch((err: unknown): void => {
                        console.error("Fullscreen request failed:", err);
                        this._setGamingMode(false);
                    });
            };
            if (browser.isFirefox()) enter();
            else this._lockOnGesture(enter);
            return;
        }
        this._armPointerLock();
        if (!(navigator.keyboard && 'lock' in navigator.keyboard)) {
            document.fullscreenElement.requestFullscreen(this._gamingFullscreenOptions())
                .catch((): void => {
                    this._fullscreenKeyboardLock = false;
                    this.requestKeyboardLock();
                });
        }
        this.requestKeyboardLock();
    }

    /**
     * Asks for the pointer lock while the gesture that entered gaming mode is
     * unspent, then runs `next` once the request settled: granted, refused,
     * or after `LOCK_GESTURE_WAIT_MS` where it has not. A request for raw
     * motion the platform refuses (Linux, Android) is asked again plainly at
     * once, still on the same gesture, since a lock request leaves it
     * unspent. An engine with no promise from the request (an old one) goes
     * straight on, and the fullscreenchange handler's request stands in.
     * @param next The fullscreen request.
     */
    _lockOnGesture(next: () => void): void {
        let done = false;
        const go = (): void => {
            if (done) return;
            done = true;
            next();
        };
        setTimeout(go, LOCK_GESTURE_WAIT_MS);
        const el = this.element;
        if (!this.inputAttached || !el || this._isStreamLocked()) {
            go();
            return;
        }
        // Older engines return nothing, or throw, where newer ones reject.
        const lock = (raw: boolean): Promise<void> | undefined =>
            raw ? el.requestPointerLock({ unadjustedMovement: true }) : el.requestPointerLock();
        const ask = (raw: boolean): void => {
            let request: Promise<void> | undefined;
            try {
                request = lock(raw);
            } catch (e) {
                go();
                return;
            }
            if (request === undefined) {
                go();
                return;
            }
            // A lock granted after the mode was left again is not the mode's to keep.
            request.then((): void => {
                if (!this.gamingMode) this._exitPointerLock();
                go();
            }, (err: DOMException | null): void => {
                if (raw && err && err.name === 'NotSupportedError') {
                    Input._rawMotionRefused = true;
                    ask(false);
                    return;
                }
                go();
            });
        };
        ask(Input._asksRawMotion());
    }

    /**
     * Hands the keyboard to the stream. A dashboard control that entered gaming
     * mode keeps focus otherwise, and the keys typed at it are the dashboard's
     * (`allow-native-input`), so not one key, Escape included, would reach the
     * game. Whatever held focus is blurred first, a text field too: the
     * keyboard is the game's for as long as the mode lasts.
     */
    _focusStream(): void {
        const el = this.element;
        if (!el || typeof el.focus !== 'function') return;
        const active = document.activeElement;
        if (active && active !== el && active !== document.body && isBlurrable(active)) {
            active.blur();
        }
        try { el.focus({ preventScroll: true }); } catch (e) { /* detached element */ }
    }

    /**
     * The fullscreen options gaming mode asks with: `keyboardLock: "browser"`
     * has the browser itself hold Escape and its own shortcuts for as long as
     * the fullscreen lasts, where the engine takes the member (Firefox 156,
     * Safari 26.4). An engine reads only the members it knows, so the getter
     * records whether this one did (`_fullscreenKeyboardLock`).
     * @returns Options for `requestFullscreen`.
     */
    _gamingFullscreenOptions(): FullscreenOptions {
        this._fullscreenKeyboardLock = false;
        const markRead = (): void => { this._fullscreenKeyboardLock = true; };
        return {
            get keyboardLock(): 'browser' {
                markRead();
                return 'browser';
            },
        };
    }

    /**
     * Publishes the mode to `ongamingmode`, releasing the keyboard and the
     * pointer as it ends: the lock is taken on the entering gesture, before
     * fullscreen, so a mode left without a fullscreen to exit (a refused
     * request, or one the page never got) holds it too.
     */
    _setGamingMode(active: boolean): void {
        if (this.gamingMode === active) return;
        this.gamingMode = active;
        if (!active) {
            this.releaseKeyboardLock();
            this._exitPointerLock();
        }
        if (this.ongamingmode) {
            this.ongamingmode(active);
        }
    }

    /**
     * Locks every key the browser or the system would otherwise take, its own
     * shortcuts (Ctrl+W, Ctrl+T) among them, for gaming mode alone: through the
     * Keyboard Lock API where it exists, else by the fullscreen request's own
     * `keyboardLock` where the engine took it (`_gamingFullscreenOptions`),
     * which holds the same keys. Only where neither holds the keys does the
     * user hear that one Escape leaves the mode. A lock the engine refuses
     * leaves the keys to the browser and the system, and only the console
     * says so.
     */
    requestKeyboardLock(): void {
        if (!this.gamingMode || !document.fullscreenElement) return;
        if (navigator.keyboard && 'lock' in navigator.keyboard) {
            navigator.keyboard.lock().catch((err: DOMException | null): void => {
                // A later request superseding this one refuses nothing.
                if (err && err.name === 'AbortError') return;
                console.warn("Input: the keyboard lock was refused, so Alt+Tab and the browser's "
                    + 'shortcuts stay outside the session:', err);
            });
            return;
        }
        if (this._fullscreenKeyboardLock) return;
        this._noticeKeyboardLockUnavailable();
    }

    /**
     * Says once per page that nothing holds Escape: without the Keyboard Lock
     * API the browser leaves fullscreen and the pointer lock on a single
     * press, which ends gaming mode, and the page can neither prevent that nor
     * see the key. Brave has the API but its Shields withhold it by default
     * with the rest of the keyboard fingerprinting surface, so the remedy is
     * named there. The notice goes to `onnotice` with a code the dashboards
     * translate and the English text as their fallback.
     */
    _noticeKeyboardLockUnavailable(): void {
        if (Input._keyboardLockNoticed) return;
        Input._keyboardLockNoticed = true;
        const brave = typeof navigator !== 'undefined' && !!navigator.brave;
        const code = brave ? 'keyboardLockBlockedByShields' : 'keyboardLockUnavailable';
        const text = brave
            ? "Brave's Shields block the keyboard lock, so a single Escape leaves gaming mode. "
              + "Allow the keyboard API for this site under the Shields fingerprinting controls to hold Escape instead."
            : 'This browser offers no keyboard lock, so a single Escape leaves gaming mode instead of reaching the session.';
        console.warn('Input: ' + text);
        if (this.onnotice) this.onnotice(code, text);
    }

    /** Hands the system keys back; a browser that never locked them ignores it. */
    releaseKeyboardLock(): void {
        if (navigator.keyboard && 'unlock' in navigator.keyboard) {
            try {
                navigator.keyboard.unlock();
            } catch (e) {
                /* nothing was locked */
            }
        }
    }
}

/**
 * Whether every touch in a list is a stylus, by the `touchType` iPadOS sets.
 * @param touches
 * @returns False for an empty list or any finger in it.
 */
function _stylusTouches(touches: TouchList | (Touch)[]): boolean {
    if (!touches || touches.length === 0) return false;
    for (let i = 0; i < touches.length; i++) {
        if (touches[i].touchType !== 'stylus') return false;
    }
    return true;
}

/** Whether an element can give up focus, as every HTML element can. */
function isBlurrable(el: Element): el is HTMLElement {
    return 'blur' in el && typeof el.blur === 'function';
}

/**
 * A handler for one kind of event where the DOM takes a listener for any. The
 * event's name decides which kind arrives, which the DOM's string-keyed
 * `addEventListener` does not carry, so this is where a handler typed for its
 * event becomes an `EventListener`.
 * @param handler The handler.
 * @returns The same function, typed as an `EventListener`.
 */
function listenerOf<E>(handler: (event: E) => void): EventListener;
function listenerOf(handler: unknown): unknown {
    return handler;
}

/**
 * Adds a listener bound to `ctx`, with `passive: false` so the handler keeps
 * `preventDefault()`.
 * @returns The tuple `removeListeners` takes, or null for an invalid target.
 */
function addListener<E>(obj: EventTarget | null, name: string, func: (this: Input, event: E) => void, ctx: Input, useCapture: boolean = false): ListenerRecord | null {
    if (!obj || typeof obj.addEventListener !== 'function') {
        console.error("addListener: Invalid target object", obj);
        return null;
    }
    const newFunc = listenerOf(ctx ? func.bind(ctx) : func);
    const options = { capture: useCapture, passive: false };
    obj.addEventListener(name, newFunc, options);
    return [obj, name, newFunc, options];
}

/** Removes listeners added by `addListener` and empties the list. */
function removeListeners(listeners: (ListenerRecord | null)[]): void {
    for (const listener of listeners) {
        if (listener && listener[0] && typeof listener[0].removeEventListener === 'function') {
            listener[0].removeEventListener(listener[1], listener[2], listener[3]);
        }
    }
    listeners.length = 0;
}
