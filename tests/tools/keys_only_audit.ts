/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The keyboard taken as keys only. The overlay is the focused text field a
 * client input method composes in, and a text helper of the client desktop
 * that acts on a held key (an input method, a hold-for-accents popup) takes
 * the key there before the page hears its repeats. The `keyboard_keys_only`
 * setting makes the overlay read-only, which offers no helper a key while
 * `keydown` and `keyup` still reach the page. It is off unless chosen or set,
 * since read-only ends composition too; the overlay follows it at once and an
 * input attached later starts from it. A field made read-only mid-composition
 * may never be sent its `compositionend`, so turning the setting on abandons a
 * composition under way in the overlay itself: the preedit is erased and the
 * keys after it are keys again.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import { KEYBOARD_KEYS_ONLY_SPEC, resolveSpec } from '../../web/selkies-web-core/lib/conditional-settings.ts';
import type { ServerSettingEntry } from '../../web/selkies-web-core/lib/conditional-settings.ts';
import { Input } from '../../web/selkies-web-core/lib/input.ts';
import { bare, standIn } from './stand_in.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [keys-only] ${label}  ${String(detail)}`);
}

/** An `Input` over an overlay that keeps only its attributes. */
function makeInput(): { input: Input; attributes: Set<string> } {
    const attributes = new Set<string>();
    const input = bare<Input>(Input);
    input._keyDownList = {};
    input.element = standIn<HTMLElement>({
        toggleAttribute(name: string, force?: boolean): boolean {
            const on = force ?? !attributes.has(name);
            if (on) attributes.add(name); else attributes.delete(name);
            return on;
        },
    });
    return { input, attributes };
}

// --- the setting -----------------------------------------------------------
{
    const resolve = (stored: string | null, server: ServerSettingEntry): unknown => resolveSpec(
        KEYBOARD_KEYS_ONLY_SPEC, { keyboard_keys_only: server }, {}, () => stored);
    check('the setting defaults off, so an input method composes as before', resolve(null, { value: false }) === false);
    check('a stored choice turns it on', resolve('true', { value: false }) === true);
    check('an operator value turns it on', resolve(null, { value: true, overridden: true }) === true);
    check('a stored choice beats an operator value that is not locked',
          resolve('false', { value: true, overridden: true }) === false);
    check('a locked value beats a stored choice', resolve('false', { value: true, locked: true }) === true);
    const posted: unknown[] = [];
    KEYBOARD_KEYS_ONLY_SPEC.propagate!(true, {}, { postToCore: (m) => posted.push(m), postSetting: () => {} });
    check('a change is propagated to the core as setKeyboardKeysOnly',
          JSON.stringify(posted) === '[{"type":"setKeyboardKeysOnly","value":true}]', JSON.stringify(posted));
}

// --- the overlay -----------------------------------------------------------
{
    /** The setting as the input holds it, read afresh so an assignment does not narrow it. */
    const held = (): boolean => Input.keysOnly;
    Input.keysOnly = false;
    const { input, attributes } = makeInput();
    input._applyKeysOnly();
    check('the overlay stays editable while the setting is off', !attributes.has('readonly'), [...attributes].join(','));
    input.setKeysOnly(true);
    check('turned on, the overlay is read-only at once', attributes.has('readonly') && held(),
          [...attributes].join(','));
    const later = makeInput();
    later.input._applyKeysOnly();
    check('an input attached later starts read-only', later.attributes.has('readonly'), [...later.attributes].join(','));
    input.setKeysOnly(false);
    check('turned off, the overlay is editable again', !attributes.has('readonly') && !held(),
          [...attributes].join(','));
}

// --- a composition under way ------------------------------------------------
/** An `Input` mid-composition that records the momentary keys it sends. */
function composing(preedit: string, inAssist = false): { input: Input; keys: number[] } {
    Input.keysOnly = false;
    const { input } = makeInput();
    const keys: number[] = [];
    input.isComposing = true;
    input._assistComposing = inAssist;
    input.compositionString = inAssist ? '' : preedit;
    input._pendingChord = null;
    input._lastTextInputCommit = null;
    input._sendMomentaryKey = (keysym: number): void => { keys.push(keysym); };
    input._clearCompositionHostSoon = (): void => {};
    input._guac_markEvent = (): boolean => true;
    return { input, keys };
}
const BACKSPACE = 0xff08;
{
    const { input, keys } = composing('\u306b\u307b');
    input.setKeysOnly(true);
    check('turned on mid-composition, the preedit streamed so far is erased',
          keys.length === 2 && keys.every((k) => k === BACKSPACE), keys.join(','));
    check('and nothing composes any more, so the next key is a key',
          !input.isComposing && input.compositionString === '', `${input.isComposing} "${input.compositionString}"`);
    input._compositionEnd(standIn<CompositionEvent>({ data: '\u65e5\u672c' }));
    check('an end that arrives after all sends nothing', keys.length === 2, keys.join(','));
}
{
    const { input, keys } = composing('', true);
    input.setKeysOnly(true);
    check('a composition in the assist field is left alone', input.isComposing && input._assistComposing && keys.length === 0,
          `${input.isComposing} ${keys.join(',')}`);
}
{
    const { input, keys } = composing('', true);
    Input.keysOnly = true;
    input._chordEchoPending = (): boolean => false;
    input._releaseZoomControl = (): void => {};
    input._resetAssist = (): void => { input._assistTyped = ''; };
    input._assistTyped = '';
    const assist = (value: string): HTMLInputElement => standIn<HTMLInputElement>({ tagName: 'INPUT', value });
    /** The soft keyboard changes the assist field to `value`. */
    const field = (value: string): void =>
        input._handleMobileInput(standIn<InputEvent>({ target: assist(value) }));
    for (const preedit of ['\u314e', '\ud558', '\ud55c']) field(preedit);
    check('a syllable composed in the assist field sends nothing until it is finished', keys.length === 0, keys.join(','));
    input._assistCompositionEnd(standIn<CompositionEvent>({ target: assist('\ud55c') }));
    check('and then the syllable without a backspace', keys.join(',') === String(0x0100d55c), keys.join(','));
    keys.length = 0;
    input._resetAssist();
    input.isComposing = true;
    field('he');
    check('Latin letters a soft keyboard composes are sent as they come', keys.join(',') === '104,101', keys.join(','));
}
Input.keysOnly = false;

process.exit(failed ? 1 : 0);
