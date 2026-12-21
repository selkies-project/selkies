/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * A clipboard direction's gate (`clipboardDirectionOpen`), which both cores
 * resolve on every `server_settings` payload and every dashboard pick: the
 * user's pick, from a locked server default, else the page's own pick, else
 * the server's default, which the deployment's clipboard policy only ever
 * closes.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import { clipboardDirectionOpen, type ServerSettingEntry } from '../../web/selkies-web-core/lib/conditional-settings.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [clipboard-directions] ${label}  ${JSON.stringify(detail)}`);
}

/** A payload with the policy for both directions and the given defaults. */
const payload = (policy: boolean, defaults: Record<string, ServerSettingEntry> = {}): Record<string, ServerSettingEntry> =>
    ({ clipboard_in_enabled: { value: policy }, clipboard_out_enabled: { value: policy }, ...defaults });

const CASES: [string, Record<string, ServerSettingEntry> | null, string | null, boolean][] = [
    ['no settings yet and no pick: open', null, null, true],
    ['no settings yet: the pick', null, 'false', false],
    ['policy open, no pick, no default: open', payload(true), null, true],
    ['policy open over a pick off: the pick holds', payload(true), 'false', false],
    ['policy closed over a pick on: closed', payload(false), 'true', false],
    ['default off and no pick: off', payload(true, { clipboard_send: { value: false }, clipboard_receive: { value: false } }), null, false],
    ['default off under a pick on: the pick', payload(true, { clipboard_send: { value: false }, clipboard_receive: { value: false } }), 'true', true],
    ['locked default off over a pick on: off', payload(true, { clipboard_send: { value: false, locked: true }, clipboard_receive: { value: false, locked: true } }), 'true', false],
    ['locked default on over a pick off: on', payload(true, { clipboard_send: { value: true, locked: true }, clipboard_receive: { value: true, locked: true } }), 'false', true],
    ['locked default on, policy closed: closed', payload(false, { clipboard_send: { value: true, locked: true }, clipboard_receive: { value: true, locked: true } }), null, false],
];

for (const [label, settings, pick, open] of CASES) {
    for (const direction of ['in', 'out'] as const) {
        const got = clipboardDirectionOpen(settings, direction, pick);
        check(`${direction}: ${label}`, got === open, got);
    }
}
const split = payload(true, { clipboard_send: { value: false } });
check('each direction reads its own default', !clipboardDirectionOpen(split, 'in', null) && clipboardDirectionOpen(split, 'out', null));
const policyIn = { clipboard_in_enabled: { value: true }, clipboard_out_enabled: { value: false } };
check('and its own policy', clipboardDirectionOpen(policyIn, 'in', 'true') && !clipboardDirectionOpen(policyIn, 'out', 'true'));

process.exit(failed === 0 ? 0 : 1);
