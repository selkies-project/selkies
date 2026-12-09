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
 * input attached later starts from it.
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

process.exit(failed ? 1 : 0);
