/* This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * Gamepad polling for the streaming cores: reads `navigator.getGamepads()` on
 * a fixed interval and reports button and axis changes in the standard layout.
 * The interval is the rate Chromium samples pads at, so a change waits on the
 * page no longer than it already waited in the browser. The on-screen touch
 * gamepad announces its own changes (`touchgamepadinput`), and is read the
 * moment it does rather than on the next tick.
 *
 * A client drives the server slots it holds, one pad each
 * (`GamepadManager._choose`): one slot outside a token that names several.
 * Pads that all fit drive at once, in the browser's order; past that, a pad
 * taken up takes a slot, so a further device's resting or noisy controls (a
 * flight stick's pots, a throttle parked at an end) never write over a pad
 * in use.
 *
 * Rumble goes the other way (`rumble`): the dual-rumble effect of the
 * Gamepad API's `vibrationActuator` (Chromium, WebKit), else Gecko's
 * `hapticActuators` pulse.
 *
 * Pads the browser could not map to the standard layout are remapped through
 * the per-platform profile database that gendb.ts generates: raw button and
 * axis indices differ across platforms for the same pad, so the lookup is
 * scoped to the platform this browser runs on, and anything unmatched
 * (ChromeOS, the BSDs) uses the evdev layout Linux browsers report. A browser
 * shows a pad on its first press, so what the pad does before its profile has
 * come waits for it: sent raw, that press would be let go as another button.
 * The wait ends after `PROFILE_WAIT_MS`, for the request may hang on a bad
 * line; the pad then goes out raw, and takes a profile that comes later once it
 * holds nothing (`GamepadManager._adoptProfile`). The page asks once for each
 * kind of pad, so the manager a reconnect makes has the answer already. A
 * trigger the profile has on an axis goes out as its button. Such pads
 * also carry the D-pad on axes 4 and 5, which is translated to the standard
 * buttons 12 to 15 where the profile names neither axis.
 *
 * A page may lend one pad to an interface of its own (a `gamepadLent` window
 * message with its `index`, or null to have it back). The session has it at
 * rest meanwhile, and until what was pressed as it came back is let go.
 * @module
 */
import { fields, isRecord } from './narrow.ts';

/** SDL control names to standard-layout indices, the target of every remap. */
const STANDARD_LAYOUT: { buttons: Record<string, number>; axes: Record<string, number> } = {
    buttons: {
        'a': 0, 'b': 1, 'x': 2, 'y': 3,
        'leftshoulder': 4, 'rightshoulder': 5,
        'lefttrigger': 6, 'righttrigger': 7,
        'back': 8, 'start': 9,
        'leftstick': 10, 'rightstick': 11,
        'dpup': 12, 'dpdown': 13, 'dpleft': 14, 'dpright': 15,
        'guide': 16
    },
    axes: {
        'leftx': 0, 'lefty': 1, 'rightx': 2, 'righty': 3
    }
};

/** Poll interval in milliseconds: Chromium samples pads every 4 ms. */
export const GP_TIMEOUT = 4;
const MAX_GAMEPADS = 4;

/** Distance from center, in axis units, a stick rests within (`GamepadManager._deadzone`). */
const STICK_DEADZONE = 0.05;

/** The standard-layout axis pairs that are one stick each. */
const STICK_AXES: Array<[number, number]> = [[0, 1], [2, 3]];

/** How far a button or a centered stick goes before it takes a pad up (`GamepadManager._takenUp`). */
const TAKE_UP = 0.5;

/** The bit of standard axis 0 in a `_takenUp` mask; the buttons take the bits below it. */
const TAKE_UP_AXIS_BIT = 24;

/** A pad's state before anything it holds has been reported. */
const DPAD_REST = (): Record<number, boolean> => ({ 12: false, 13: false, 14: false, 15: false });

/** The longest effect the Gamepad API plays at once, in milliseconds. */
const RUMBLE_MAX_MS = 5000;

/** How long an unmapped pad's controls wait for its profile, in milliseconds from the request. */
const PROFILE_WAIT_MS = 2000;

/** How long each step a pad made during that wait lasts as it goes out: a frame at 60 Hz, since games read a pad once a frame. */
const WAITED_STEP_MS = 17;

/** The remap database platform this browser's pads are looked up under. */
const JSDB_PLATFORM: string = (() => {
    const ua = (typeof navigator !== 'undefined' && navigator.userAgent) || '';
    if (/iPhone|iPad|iPod/i.test(ua)) return 'ios';
    if (/Android/i.test(ua)) return 'android';
    if (/Windows/i.test(ua)) return 'windows';
    if (/Macintosh|Mac OS X/i.test(ua)) return 'mac';
    return 'linux';
})();

/** A raw-to-standard remap profile. */
export interface RemapProfile {
  buttons: Record<number, number>;
  axes: Record<number, number>;
  /** The analog triggers on an axis of their own: raw axis to standard button. */
  triggers: Record<number, number>;
  /** Whether raw axes 4 and 5, neither named by the profile, are the D-pad. */
  dpadAxes: boolean;
}

/** A profile the page has asked for. */
interface ProfileRequest {
  /** When it was asked for (`performance.now`). */
  at: number;
  /** The profile, or null where there is none; undefined until the answer has come. */
  profile?: RemapProfile | null;
  /** Settles with `profile`, and with null where the request failed. */
  answer: Promise<RemapProfile | null>;
}

/** The profiles asked for in the page's life, by pad id; a request that failed leaves, to be made again. */
const profileRequests = new Map<string, ProfileRequest>();

/** One pad's tracked state. */
export interface PadState {
  axes: number[];
  buttons: number[];
  dpadAxisState: Record<number, boolean>;
  remapProfile: RemapProfile | null;
  /** Until when the pad's controls wait for a profile on its way (`performance.now`), or null. */
  profileWait: number | null;
  /** A profile that came after the wait, until the pad takes it. */
  lateProfile: RemapProfile | null;
  /**
   * What the buttons did during the wait, oldest first: the raw values of those
   * pressed, an entry for each change of which they are.
   */
  waited: Array<Map<number, number>>;
  /** The step of `waited` that went out last. */
  step: Map<number, number>;
  /** When the next step of `waited` goes out. */
  stepAt: number;
  /** The raw trigger axes that have read other than 0, which one not heard from yet does. */
  triggersHeard: Set<number>;
  deadzoned?: number[];
}

/**
 * A pad's `vibrationActuator` that a page builds itself, as the touch gamepad
 * does: the Gamepad API's dual-rumble effect, with `reset` where it has one,
 * each settling as the engine's do.
 */
export interface RumbleActuator {
  playEffect: (effect: string, params: Record<string, number>) => Promise<GamepadHapticsResult>;
  reset?: () => Promise<GamepadHapticsResult>;
}

/** What of a pad is read on a tick. */
type PadNow = Pick<Gamepad, 'id' | 'mapping' | 'axes' | 'buttons'>;

/** The pad lent to the page's own interface, or null. The page's, so a manager made anew by a reconnect goes by it too. */
let lentPad: number | null = null;
/** The pads that came back with something pressed, which was not pressed for the session. */
const comingBack = new Set<number>();

/** Called on every button change. */
export type ButtonCallback = (index: number, button: number, value: number, pressed: boolean) => void;
/** Called on every axis change. */
export type AxisCallback = (index: number, axis: number, value: number) => void;
/** Called periodically while any control is held. */
export type HeldCallback = () => void;
/** Called when the driving pad changes. */
export type ActiveCallback = (gamepad: Gamepad | null, switched: boolean, position: number) => void;

/**
 * Polls every connected pad and reports changes through callbacks.
 *
 * Polling starts in the constructor and runs until `destroy`; `enable` and
 * `disable` pause it without losing per-pad state.
 */
export class GamepadManager {
    gamepad: Gamepad | null;
    onButton: ButtonCallback;
    onAxis: AxisCallback;
    onHeld: HeldCallback | null;
    onActive: ActiveCallback | null;
    /** Per slot the client holds, in its order, the browser index of the pad driving it, or null. */
    drivers: Array<number | null> = [null];
    /** Per pad, the controls that held it taken up at the last tick (`_takenUp`). */
    _takenUpAt: Record<number, number> = {};
    /** Per pad, the tick it was last taken up, so the driver idle longest gives way first. */
    _usedAt: Record<number, number> = {};
    _tick = 0;
    _lastHeldBeat = 0;
    state: Record<number, PadState> = {};
    _active = true;
    interval: ReturnType<typeof setInterval>;
    _onTouchInput: () => void;
    _onLent: (event: MessageEvent) => void;
    /** Pads play the rumble relayed to them (the dashboards' toggle). */
    rumbleEnabled = true;
    /** Per target of `rumble` (a pad's index, or `all`), whether an effect plays. */
    _rumbling: Record<string, boolean> = {};

    /**
     * @param gamepad Pad the manager was created for, kept for the caller.
     * @param onButton Called with the pad slot and standard-layout button index on every change.
     * @param onAxis Called with the pad slot and standard-layout axis index on every change.
     * @param onHeld Called about ten times a second while any control is away from rest, so the server can neutralize a held pad
     *     whose client died without a transport close.
     * @param onActive Called with the pad that now drives the slot at `position` among
     *     those the client holds, or null when none does; `switched` when it
     *     replaces another, whose held controls the slot must drop, rather than
     *     announcing the same pad again.
     */
    constructor(gamepad: Gamepad | null, onButton: ButtonCallback, onAxis: AxisCallback, onHeld?: HeldCallback | null, onActive?: ActiveCallback | null) {
        this.gamepad = gamepad;
        this.onButton = onButton;
        this.onAxis = onAxis;
        this.onHeld = onHeld || null;
        this.onActive = onActive || null;
        this.interval = setInterval(() => {
            this._poll();
        }, GP_TIMEOUT);
        this._onTouchInput = () => this._poll();
        window.addEventListener('touchgamepadinput', this._onTouchInput);
        this._onLent = ({ origin, data }) => {
            if (origin !== window.location.origin || !isRecord(data) || data.type !== 'gamepadLent') return;
            lentPad = typeof data.index === 'number' ? data.index : null;
            if (lentPad !== null) comingBack.add(lentPad);
        };
        window.addEventListener('message', this._onLent);
    }

    /** The pad driving the client's first slot, or null. */
    get active(): number | null {
        return this.drivers[0];
    }

    /**
     * Holds `count` slots (a token's list, else one); a pad driving one beyond
     * them gives it up.
     * @param count
     */
    setSlotCount(count: number): void {
        const n = Math.max(1, Math.trunc(count) || 0);
        while (this.drivers.length > n) {
            const position = this.drivers.length - 1;
            if (this.drivers[position] !== null) this._setDriver(position, null, null);
            this.drivers.pop();
        }
        while (this.drivers.length < n) this.drivers.push(null);
    }

    /**
     * The position among the client's slots of the one pad `i` drives, or -1.
     * @param i
     * @returns
     */
    drivenPosition(i: number): number {
        return this.drivers.indexOf(i);
    }

    /** Resumes polling. */
    enable(): void {
        if (!this._active) {
            this._active = true;
            console.log("GamepadManager polling activated.");
        }
    }

    /** Pauses polling, and stops a rumble playing; the per-pad state is kept. */
    disable(): void {
        if (this._active) {
            this._active = false;
            this.stopRumble();
            console.log("GamepadManager polling deactivated.");
        }
    }

    /**
     * Gives a pad its remap profile: at once where the page has the answer,
     * else when it comes, the pad's controls waiting `PROFILE_WAIT_MS` for it
     * from when it was asked for.
     * @param gamepadId The pad's `vendor-product` id, four hex digits each.
     * @param state The pad's entry in `this.state`.
     */
    _loadRemapProfile(gamepadId: string, state: PadState): void {
        let request = profileRequests.get(gamepadId);
        if (request?.profile !== undefined) {
            state.remapProfile = request.profile;
            return;
        }
        if (!request) {
            request = { at: performance.now(), answer: this._requestProfile(gamepadId) };
            profileRequests.set(gamepadId, request);
        }
        state.profileWait = request.at + PROFILE_WAIT_MS;
        void request.answer.then((profile) => {
            if (state.profileWait === null) {
                state.lateProfile = profile;
            } else {
                state.remapProfile = profile;
                state.profileWait = null;
            }
        });
    }

    /**
     * Fetches a pad's remap profile as a map from raw to standard-layout
     * indices, and keeps it, or that there is none, for the life of the page.
     * @param gamepadId The pad's `vendor-product` id, four hex digits each.
     * @returns The profile, or null where there is none or the request failed: the pad stays on the browser's mapping.
     */
    async _requestProfile(gamepadId: string): Promise<RemapProfile | null> {
        const url = `jsdb/${JSDB_PLATFORM}/${gamepadId}.json`;
        let profile: RemapProfile | null | undefined;

        try {
            console.log(`Attempting to load mapping for ${gamepadId} from ${url}`);
            const response = await fetch(url);

            if (response.ok) {
                profile = this._parseProfile(fields(await response.json()));
                console.log(`Successfully loaded custom mapping for: ${gamepadId}`);
            } else if (response.status === 404) {
                profile = null;
                console.log(`No custom mapping file found for ${gamepadId}. Using browser default.`);
            } else {
                console.warn(`Failed to load mapping for ${gamepadId} (HTTP Status: ${response.status})`);
            }
        } catch (error) {
            console.error(`Error fetching or parsing mapping file for ${gamepadId}:`, error);
        }

        const request = profileRequests.get(gamepadId);
        if (profile === undefined) profileRequests.delete(gamepadId);
        else if (request) request.profile = profile;
        return profile ?? null;
    }

    /**
     * The remap profile a database entry describes.
     * @param entry SDL control names, each with the raw button or axis it is on.
     * @returns
     */
    _parseProfile(entry: Record<string, unknown>): RemapProfile {
        const profile: RemapProfile = { buttons: {}, axes: {}, triggers: {}, dpadAxes: true };
        const namedAxes: number[] = [];
        for (const sdlName in entry) {
            const raw = fields(entry[sdlName]);
            if (typeof raw.index !== 'number') continue;
            if (raw.type === 'button') {
                const standardIndex = STANDARD_LAYOUT.buttons[sdlName];
                if (standardIndex !== undefined) {
                    profile.buttons[raw.index] = standardIndex;
                }
            } else if (raw.type === 'axis') {
                const standardIndex = STANDARD_LAYOUT.axes[sdlName];
                if (standardIndex !== undefined) {
                    profile.axes[raw.index] = standardIndex;
                } else if (sdlName === 'lefttrigger' || sdlName === 'righttrigger') {
                    profile.triggers[raw.index] = STANDARD_LAYOUT.buttons[sdlName];
                }
                if (!sdlName.startsWith('dp')) namedAxes.push(raw.index);
            }
        }
        profile.dpadAxes = !namedAxes.includes(4) && !namedAxes.includes(5);
        // An axis two controls share is no trigger of its own.
        for (const x of namedAxes) {
            if (namedAxes.indexOf(x) !== namedAxes.lastIndexOf(x)) delete profile.triggers[x];
        }
        return profile;
    }

    /**
     * Moves a pad that went out raw onto the profile that came late, once it
     * holds nothing the profile has elsewhere, so that no control is pressed
     * under one mapping and let go under the other: no button, no stick axis
     * pushed past `TAKE_UP`, and no trigger pulled as far. What such an axis
     * still reports, a trigger that rests at an end among them, is let go raw.
     * @param i
     * @param state The pad's entry in `this.state`.
     * @param profile
     */
    _adoptProfile(i: number, state: PadState, profile: RemapProfile): void {
        if (state.buttons.some((value) => value !== 0)) return;
        const moved: number[] = [];
        for (let x = 0; x < state.axes.length; x++) {
            const v = state.axes[x];
            if (v === 0) continue;
            if (profile.triggers[x] !== undefined) {
                if (v > -TAKE_UP) return;
            } else if (profile.axes[x] === undefined || profile.axes[x] === x) {
                continue;
            } else if (Math.abs(v) >= TAKE_UP) {
                return;
            }
            moved.push(x);
        }
        for (const x of moved) {
            if (x !== 4 && x !== 5) this.onAxis(i, x, 0);
            state.axes[x] = 0;
        }
        if (!profile.dpadAxes) {
            for (const button of [12, 13, 14, 15]) {
                if (state.dpadAxisState[button]) this.onButton(i, button, 0, false);
            }
            state.dpadAxisState = DPAD_REST();
        }
        state.remapProfile = profile;
        state.lateProfile = null;
    }

    /**
     * Notes what the buttons do while the pad waits for its profile: a new
     * entry when another set of them is pressed than in the last one, gone out
     * or not, else each at the furthest it went.
     * @param gp
     * @param state The pad's entry in `this.state`.
     */
    _noteWaiting(gp: PadNow, state: PadState): void {
        const pressed = new Map<number, number>();
        for (let x = 0; x < gp.buttons.length; x++) {
            const value = gp.buttons[x]?.value;
            if (value) pressed.set(x, value);
        }
        const last = state.waited.at(-1) ?? state.step;
        if (pressed.size === last.size && [...pressed.keys()].every((x) => last.has(x))) {
            for (const [x, value] of pressed) last.set(x, Math.max(value, last.get(x) ?? 0));
        } else {
            state.waited.push(pressed);
        }
    }

    /**
     * One polling tick: reports changed buttons and axes for every connected
     * pad and forgets pads that disconnected. What the buttons did while the
     * profile loaded goes out in its order, each step for WAITED_STEP_MS, and
     * what they do meanwhile behind it.
     */
    _poll(): void {
        if (!this._active) {
            return;
        }
        const gamepads = navigator.getGamepads();
        this._choose(gamepads);
        for (let i = 0; i < MAX_GAMEPADS; i++) {
            let currentGp: PadNow | null = gamepads[i];
            if (currentGp) {
                let gpState = this.state[i];

                if (!gpState) {
                    gpState = this.state[i] = {
                        axes: new Array<number>(currentGp.axes.length).fill(0),
                        buttons: new Array<number>(currentGp.buttons.length).fill(0),
                        dpadAxisState: DPAD_REST() as Record<number, boolean>,
                        remapProfile: null,
                        profileWait: null,
                        lateProfile: null,
                        waited: [],
                        step: new Map<number, number>(),
                        stepAt: 0,
                        triggersHeard: new Set<number>(),
                    };

                    if (currentGp.mapping !== 'standard') {
                        const match = currentGp.id.match(/Vendor: ([0-9a-f]{4}) Product: ([0-9a-f]{4})/i);
                        if (match) {
                            const vendor = match[1].toLowerCase();
                            const product = match[2].toLowerCase();
                            const gamepadId = `${vendor}-${product}`;
                            this._loadRemapProfile(gamepadId, gpState);
                        }
                    }
                }
                if (this.drivers.indexOf(i) < 0) continue;
                if (gpState.profileWait !== null) {
                    if (performance.now() < gpState.profileWait) {
                        this._noteWaiting(currentGp, gpState);
                        continue;
                    }
                    gpState.profileWait = null;
                }
                if (gpState.lateProfile) this._adoptProfile(i, gpState, gpState.lateProfile);
                if (this._isAway(i, currentGp)) currentGp = this._resting(currentGp, gpState);

                if (gpState.buttons.length !== currentGp.buttons.length) {
                    gpState.buttons = new Array<number>(currentGp.buttons.length).fill(0);
                }
                if (gpState.axes.length !== currentGp.axes.length) {
                    gpState.axes = new Array<number>(currentGp.axes.length).fill(0);
                }

                const holding = gpState.stepAt > 0 && performance.now() < gpState.stepAt;
                if (holding || gpState.waited.length > 0) this._noteWaiting(currentGp, gpState);
                const waited = holding ? undefined : gpState.waited.shift();
                if (waited) gpState.step = waited;
                gpState.stepAt = holding ? gpState.stepAt : waited ? performance.now() + WAITED_STEP_MS : 0;
                for (let x = 0; !holding && x < currentGp.buttons.length; x++) {
                    if (currentGp.buttons[x] === undefined) continue;
                    const value = waited ? waited.get(x) ?? 0 : currentGp.buttons[x].value;
                    const pressed = waited ? value > 0 : currentGp.buttons[x].pressed;
                    let buttonIndex = x;

                    if (currentGp.mapping !== "standard" && navigator.userAgent.includes("Firefox")) {
                        if (x === 2) buttonIndex = 3;
                        else if (x === 3) buttonIndex = 2;
                    }

                    if (gpState.buttons[x] !== value) {
                        if (gpState.remapProfile) {
                            const standardIndex = gpState.remapProfile.buttons[buttonIndex];
                            if (standardIndex !== undefined) {
                                buttonIndex = standardIndex;
                            } else {
                                continue;
                            }
                        }
                        this.onButton(i, buttonIndex, value, pressed);
                        gpState.buttons[x] = value;
                    }
                }

                const axes = this._deadzone(currentGp, gpState);
                for (let x = 0; x < currentGp.axes.length; x++) {
                    if (currentGp.axes[x] === undefined) continue;

                    const trigger = gpState.remapProfile?.triggers[x];
                    if (trigger !== undefined) {
                        if (currentGp.axes[x] !== 0) gpState.triggersHeard.add(x);
                        const pulled = gpState.triggersHeard.has(x) ? Math.min(1, Math.max(0, (currentGp.axes[x] + 1) / 2)) : 0;
                        if (gpState.axes[x] !== pulled) {
                            this.onButton(i, trigger, pulled, pulled > 0);
                            gpState.axes[x] = pulled;
                        }
                        continue;
                    }

                    const val = axes[x];

                    if (gpState.axes[x] !== val) {
                        const isUniversalDpadAxis = (currentGp.mapping !== 'standard' && (x === 4 || x === 5) &&
                            gpState.remapProfile?.axes[x] === undefined);

                        if (!isUniversalDpadAxis) {
                            let axisIndex = x;
                            if (gpState.remapProfile && gpState.remapProfile.axes[x] !== undefined) {
                                axisIndex = gpState.remapProfile.axes[x];
                            }
                            this.onAxis(i, axisIndex, val);
                        }

                        gpState.axes[x] = val;
                    }
                }

                if (currentGp.mapping !== 'standard' && currentGp.axes.length >= 6 && gpState.remapProfile?.dpadAxes !== false) {
                    const axisThreshold = 0.5;
                    const dpad = {
                        up: currentGp.axes[5] < -axisThreshold,
                        down: currentGp.axes[5] > axisThreshold,
                        left: currentGp.axes[4] < -axisThreshold,
                        right: currentGp.axes[4] > axisThreshold,
                    };

                    if (dpad.up !== gpState.dpadAxisState[12]) {
                        this.onButton(i, 12, dpad.up ? 1 : 0, dpad.up);
                        gpState.dpadAxisState[12] = dpad.up;
                    }
                    if (dpad.down !== gpState.dpadAxisState[13]) {
                        this.onButton(i, 13, dpad.down ? 1 : 0, dpad.down);
                        gpState.dpadAxisState[13] = dpad.down;
                    }
                    if (dpad.left !== gpState.dpadAxisState[14]) {
                        this.onButton(i, 14, dpad.left ? 1 : 0, dpad.left);
                        gpState.dpadAxisState[14] = dpad.left;
                    }
                    if (dpad.right !== gpState.dpadAxisState[15]) {
                        this.onButton(i, 15, dpad.right ? 1 : 0, dpad.right);
                        gpState.dpadAxisState[15] = dpad.right;
                    }
                }

            } else if (this.state[i]) {
                delete this.state[i];
            }
        }

        if (this.onHeld && this._anyHeld()) {
            const now = Date.now();
            if (now - this._lastHeldBeat >= 100) {
                this._lastHeldBeat = now;
                this.onHeld();
            }
        }
    }

    /**
     * Whether the session is to have pad `i` at rest: it is lent, or came back with something still pressed.
     * @param i
     * @param gp
     * @returns
     */
    _isAway(i: number, gp: PadNow): boolean {
        if (lentPad === i) return true;
        if (!comingBack.has(i)) return false;
        if (gp.buttons.some((button) => button.value >= TAKE_UP)) return true;
        comingBack.delete(i);
        return false;
    }

    /**
     * A pad as it is with nothing pressed, for the tick to let go of what it reported.
     * @param gp
     * @param state The pad's entry in `this.state`.
     * @returns
     */
    _resting(gp: PadNow, state: PadState): PadNow {
        return {
            id: gp.id, mapping: gp.mapping,
            buttons: gp.buttons.map(() => ({ pressed: false, touched: false, value: 0 })),
            // A trigger that is on an axis rests at its end.
            axes: gp.axes.map((_, x) => (state.remapProfile?.triggers[x] === undefined ? 0 : -1)),
        };
    }

    /**
     * Picks the pads that drive the slots. Pads that all fit drive at once, in
     * the browser's order, so with slots 3 and 4 its pad 0 drives 3 and pad 1
     * drives 4. Past that, a pad whose control is taken up (`_takenUp`) takes a
     * free slot, else the one whose pad was taken up longest ago, and until
     * one is, the slots keep their pads. A pad that went away gives its slot up.
     * @param gamepads
     */
    _choose(gamepads: Array<Gamepad | null>): void {
        this._tick++;
        const connected: number[] = [];
        const takenUp: number[] = [];
        for (let i = 0; i < MAX_GAMEPADS; i++) {
            const gp = gamepads[i];
            if (!gp) {
                delete this._takenUpAt[i];
                delete this._usedAt[i];
                continue;
            }
            connected.push(i);
            const now = this._takenUp(gp);
            if (now & ~(this._takenUpAt[i] || 0)) {
                this._usedAt[i] = this._tick;
                if (this.drivers.indexOf(i) < 0) takenUp.push(i);
            }
            this._takenUpAt[i] = now;
        }
        for (let position = 0; position < this.drivers.length; position++) {
            const i = this.drivers[position];
            if (i !== null && !gamepads[i]) this._setDriver(position, null, null);
        }
        const claims = connected.length <= this.drivers.length
            ? connected.filter((i) => this.drivers.indexOf(i) < 0) : takenUp;
        const claimed = new Set<number>();
        for (const i of claims) {
            let position = this.drivers.indexOf(null);
            if (position < 0) {
                let oldest = Infinity;
                for (let p = 0; p < this.drivers.length; p++) {
                    const driver = this.drivers[p];
                    const used = driver === null ? 0 : this._usedAt[driver] || 0;
                    if (!claimed.has(p) && used < oldest) {
                        oldest = used;
                        position = p;
                    }
                }
            }
            if (position < 0) break;
            claimed.add(position);
            this._setDriver(position, i, gamepads[i]);
        }
    }

    /**
     * The controls a pad is being used with, as a mask: each button pressed
     * past `TAKE_UP`, and, on a standard-mapped pad, whose stick axes rest
     * centered, each stick axis pushed past it. An unmapped pad's axes are
     * left out, since they may rest anywhere. A control that joins the mask
     * takes the pad up, whatever else it holds.
     * @param gp
     * @returns
     */
    _takenUp(gp: Gamepad): number {
        let mask = 0;
        for (let x = 0; x < gp.buttons.length && x < TAKE_UP_AXIS_BIT; x++) {
            const b = gp.buttons[x];
            if (b && b.value >= TAKE_UP) mask |= 1 << x;
        }
        if (gp.mapping === 'standard') {
            for (let x = 0; x < 4 && x < gp.axes.length; x++) {
                if (Math.abs(gp.axes[x] || 0) >= TAKE_UP) mask |= 1 << (TAKE_UP_AXIS_BIT + x);
            }
        }
        return mask;
    }

    /**
     * Hands the slot at `position` to pad `next` (null: to none). Neither
     * pad's controls count as reported any more, so the next tick sends the
     * new pad's whole state onto the slot the switch cleared, and what either
     * did while its profile loaded is over.
     * @param position
     * @param next
     * @param gp The pad at `next`.
     */
    _setDriver(position: number, next: number | null, gp: Gamepad | null): void {
        const previous = this.drivers[position];
        const switched = previous !== null;
        for (const i of [previous, next]) {
            this._unreport(i);
            if (i !== null && this.state[i]) this.state[i].waited = [];
        }
        this.drivers[position] = next;
        if (this.onActive) this.onActive(gp, switched, position);
    }

    /** Forgets what pad `i` reported, as if it had held nothing. */
    _unreport(i: number | null): void {
        const s = i === null ? null : this.state[i];
        if (!s) return;
        s.buttons.fill(0);
        s.axes.fill(0);
        s.dpadAxisState = DPAD_REST() as Record<number, boolean>;
    }

    /**
     * A pad the browser reports gone: if it drove a slot, the slot is given
     * up at once, even while polling is paused.
     * @param index
     */
    padGone(index: number): void {
        delete this._takenUpAt[index];
        delete this._usedAt[index];
        delete this.state[index];
        const position = this.drivers.indexOf(index);
        if (position >= 0) this._setDriver(position, null, null);
    }

    /**
     * Announces each pad that drives a slot again, and has its whole state
     * sent anew: the slots changed, or a channel reopened.
     */
    reannounce(): void {
        let gamepads: Array<Gamepad | null>;
        try {
            gamepads = navigator.getGamepads();
        } catch (e) {
            return;
        }
        for (let position = 0; position < this.drivers.length; position++) {
            const i = this.drivers[position];
            const gp = i === null ? null : gamepads[i];
            if (!gp) continue;
            this._unreport(i);
            if (this.onActive) this.onActive(gp, false, position);
        }
    }

    /**
     * The pad's axes with the rest noise of its sticks cut. A stick is one
     * point, so it rests while that point is within `STICK_DEADZONE` of center
     * and reads as reported past it: cutting each axis on its own pins the
     * minor axis of a push near a cardinal direction to zero, and then jumps
     * it. Only axes known to pair as a stick are taken together, a
     * standard-mapped pad's first four or what its remap profile names;
     * any other axis is cut on its own. The values past the cut are left
     * as they are, since the game applies its own deadzone to them.
     * @param gp
     * @param state The pad's entry in `this.state`.
     * @returns
     */
    _deadzone(gp: PadNow, state: PadState): number[] {
        const out = state.deadzoned || (state.deadzoned = []);
        out.length = gp.axes.length;
        for (let x = 0; x < gp.axes.length; x++) {
            const v = gp.axes[x];
            out[x] = (v === undefined || Math.abs(v) < STICK_DEADZONE) ? 0 : v;
        }
        for (const [a, b] of STICK_AXES) {
            const ra = this._rawAxis(gp, state, a);
            const rb = this._rawAxis(gp, state, b);
            if (ra < 0 || rb < 0) continue;
            const rest = Math.hypot(gp.axes[ra] || 0, gp.axes[rb] || 0) < STICK_DEADZONE;
            out[ra] = rest ? 0 : (gp.axes[ra] || 0);
            out[rb] = rest ? 0 : (gp.axes[rb] || 0);
        }
        return out;
    }

    /**
     * The raw index of a standard-layout axis on this pad, or -1 where the
     * pad's layout does not say which it is.
     * @param gp
     * @param state
     * @param standard
     * @returns
     */
    _rawAxis(gp: PadNow, state: PadState, standard: number): number {
        if (gp.mapping === 'standard') return standard < gp.axes.length ? standard : -1;
        if (!state.remapProfile) return -1;
        for (const raw in state.remapProfile.axes) {
            if (state.remapProfile.axes[raw] === standard) return Number(raw);
        }
        return -1;
    }

    /**
     * True while any tracked pad has a button pressed or an axis away from
     * rest. Axes that idle off-zero (some trigger conventions) read as held;
     * that only sustains the heartbeat, which is harmless.
     */
    _anyHeld(): boolean {
        for (const i in this.state) {
            const s = this.state[i];
            if (s.buttons.some((v) => v !== 0) || s.axes.some((v) => v !== 0)) {
                return true;
            }
        }
        return false;
    }

    /**
     * Plays a rumble on every connected pad that can, or on pad `index` alone:
     * both motors for `durationMs`, at most the Gamepad API's 5 s, a new call
     * replacing the one before; 0 on both motors stops it. Gecko's pulse has
     * one motor, which takes the stronger level. Nothing plays while rumble is
     * off or polling is paused, and a stop with nothing playing is not sent.
     * @param strong Strong (low-frequency) motor, 0 to 1.
     * @param weak Weak (high-frequency) motor, 0 to 1.
     * @param durationMs
     * @param index The pad driving the slot the rumble is for, where the client drives several; null for every pad.
     */
    rumble(strong: number, weak: number, durationMs: number, index: number | null = null): void {
        const off = !(strong > 0 || weak > 0) || !this.rumbleEnabled || !this._active;
        const target = index === null ? 'all' : String(index);
        if (off && !this._rumbling[target]) return;
        this._rumbling[target] = !off;
        durationMs = Math.min(RUMBLE_MAX_MS, Math.max(0, durationMs || 0));
        let pads: Array<Gamepad | null>;
        try {
            pads = Array.from(navigator.getGamepads());
        } catch (e) {
            return;
        }
        for (const pad of pads) {
            if (!pad || !pad.connected) continue;
            if (index !== null && pad.index !== index) continue;
            const actuator: GamepadHapticActuator | null | undefined = pad.vibrationActuator;
            if (actuator && typeof actuator.playEffect === 'function') {
                const done: Promise<GamepadHapticsResult> | undefined = (off && typeof actuator.reset === 'function')
                    ? actuator.reset()
                    : actuator.playEffect('dual-rumble', {
                        startDelay: 0, duration: off ? 0 : durationMs,
                        strongMagnitude: off ? 0 : strong, weakMagnitude: off ? 0 : weak,
                    });
                if (done !== undefined) done.catch(() => {});
                continue;
            }
            const haptic = (pad as Gamepad & { hapticActuators?: Array<{ pulse: (v: number, d: number) => Promise<void> }> }).hapticActuators?.[0];
            if (haptic && typeof haptic.pulse === 'function') {
                const done: Promise<void> | undefined = haptic.pulse(off ? 0 : Math.max(strong, weak), off ? 0 : durationMs);
                if (done !== undefined) done.catch(() => {});
            }
        }
    }

    /** Stops a rumble playing on the pads, if one is. */
    stopRumble(): void {
        for (const target of Object.keys(this._rumbling)) {
            this.rumble(0, 0, 0, target === 'all' ? null : Number(target));
        }
    }

    /**
     * Turns rumble on or off; off stops one playing.
     * @param on
     */
    setRumbleEnabled(on: boolean): void {
        this.rumbleEnabled = !!on;
        if (!this.rumbleEnabled) this.stopRumble();
    }

    /** Stops polling and any rumble, and forgets every pad. */
    destroy(): void {
        this.stopRumble();
        clearInterval(this.interval);
        window.removeEventListener('touchgamepadinput', this._onTouchInput);
        window.removeEventListener('message', this._onLent);
        this.state = {};
        console.log("GamepadManager destroyed.");
    }
}
