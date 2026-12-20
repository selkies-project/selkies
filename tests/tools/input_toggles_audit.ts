/*
 * This Source Code Form is subject to the terms of the Mozilla Public
 * License, v. 2.0. If a copy of the MPL was not distributed with this
 * file, You can obtain one at https://mozilla.org/MPL/2.0/.
 */

/**
 * The input handler's on/off settings, which both cores carry through one
 * table (`lib/input-toggles.ts`). Each toggle starts at its setting's default;
 * a dashboard pick is persisted and applied, a settings message is applied
 * and not persisted, a `server_settings` payload re-resolves every toggle off
 * the shared ladder and applies only the ones that changed, and a handler
 * made later is given every value at once. Each toggle answers the message
 * its setting posts to the core. A setting of two named values (`ime_preedit`)
 * is picked, pushed, stored and resolved by its names, and the handler told
 * whether it holds the one that turns it on.
 *
 * Prints one PASS/FAIL line per check and exits non-zero if any failed.
 * @module
 */

import type { ServerSettingEntry } from '../../web/selkies-web-core/lib/conditional-settings.ts';
import { createInputToggles, INPUT_TOGGLES } from '../../web/selkies-web-core/lib/input-toggles.ts';

let failed = 0;

/** Prints one check's line and counts a failure. */
function check(label: string, ok: boolean, detail: unknown = ''): void {
    if (!ok) failed++;
    console.log(`${ok ? 'PASS' : 'FAIL'}  [input-toggles] ${label}  ${JSON.stringify(detail)}`);
}

/** Toggles over a handler that logs each call and a store that keeps each pick. */
function rig(attached = true): {
    toggles: ReturnType<typeof createInputToggles>;
    calls: string[];
    stored: Map<string, string>;
    attach: () => void;
} {
    const calls: string[] = [];
    const stored = new Map<string, string>();
    const log = (name: string) => (on: boolean): void => { calls.push(`${name}(${on})`); };
    const handler = {
        setRawPointerMotion: log('setRawPointerMotion'),
        setMacCmdAsCtrl: log('setMacCmdAsCtrl'),
        setMacCtrlClickAsRightClick: log('setMacCtrlClickAsRightClick'),
        setKeysOnly: log('setKeysOnly'),
        setMacOptionAsAlt: log('setMacOptionAsAlt'),
        setPreeditOnPage: log('setPreeditOnPage'),
    };
    const toggles = createInputToggles({
        handler: () => (attached ? handler : null),
        readStored: (key: string) => stored.get(key) ?? null,
        store: (key: string, value: boolean | string) => { stored.set(key, String(value)); },
    });
    return { toggles, calls, stored, attach: () => { attached = true; } };
}

/** A payload that gives every toggle `entry(toggle's default)`. */
function payload(entry: (fallback: unknown) => ServerSettingEntry): Record<string, ServerSettingEntry> {
    return Object.fromEntries(INPUT_TOGGLES.map((t) => [t.spec.serverKey, entry(t.spec.fallback)]));
}

const defaults = INPUT_TOGGLES.map((t) => `${t.setter}(${t.named ? t.spec.fallback === t.named[0] : t.spec.fallback === true})`);

{
    const posted: unknown[] = [];
    for (const toggle of INPUT_TOGGLES) {
        toggle.spec.propagate?.(true, {}, { postSetting: () => {}, postToCore: (message) => { posted.push(message.type); } });
    }
    check('each toggle answers the message its setting posts to the core',
          JSON.stringify(posted) === JSON.stringify(INPUT_TOGGLES.map((t) => t.message)), posted);
}

{
    const { toggles, calls } = rig();
    toggles.applyAll();
    check('a handler is given every toggle at its default', JSON.stringify(calls) === JSON.stringify(defaults), calls);
}

{
    const { toggles, calls } = rig();
    toggles.seed('raw_pointer_motion', false);
    check('a seed applies nothing by itself', calls.length === 0, calls);
    toggles.applyAll();
    check('a handler is given the seeded value', calls[0] === 'setRawPointerMotion(false)', calls);
}

for (const toggle of INPUT_TOGGLES) {
    const { toggles, calls, stored } = rig();
    const on = toggle.named ? toggle.spec.fallback !== toggle.named[0] : toggle.spec.fallback !== true;
    const value = toggle.named ? toggle.named[on ? 0 : 1] : on;
    const handled = toggles.pick(toggle.message, value);
    check(`${toggle.message}: a pick is persisted and applied`,
          handled && stored.get(toggle.spec.storageKey) === String(value)
          && JSON.stringify(calls) === JSON.stringify([`${toggle.setter}(${on})`]), { handled, stored: [...stored], calls });
}

{
    const { toggles, calls, stored } = rig();
    const warned: unknown[] = [];
    const warn = console.warn;
    console.warn = (...args: unknown[]): void => { warned.push(args); };
    const handled = toggles.pick('setMacCmdAsCtrl', 'yes');
    console.warn = warn;
    check('a pick that is not a boolean is taken, warned of, and neither stored nor applied',
          handled && warned.length === 1 && stored.size === 0 && calls.length === 0, { handled, warned, calls });
    check('a message that is no toggle\'s is left to the core',
          !toggles.pick('setVolume', 1) && !toggles.pick(undefined, true) && calls.length === 0);
}

{
    const { toggles, calls, stored } = rig();
    toggles.push({ keyboard_keys_only: 1, mac_cmd_as_ctrl: 0, debug: true });
    check('a settings message applies the toggles it carries, as booleans, in table order',
          JSON.stringify(calls) === JSON.stringify(['setMacCmdAsCtrl(false)', 'setKeysOnly(true)']), calls);
    check('a settings message persists nothing', stored.size === 0, [...stored]);
}

{
    const { toggles, calls, stored } = rig();
    toggles.resolve(payload((fallback) => ({ value: fallback })));
    check('a payload at every default applies nothing', calls.length === 0, calls);
    stored.set('keyboard_keys_only', 'true');
    toggles.resolve(payload((fallback) => ({ value: fallback })));
    check('a stored pick wins over a server value that is not locked', JSON.stringify(calls) === '["setKeysOnly(true)"]', calls);
    calls.length = 0;
    toggles.resolve(payload((fallback) => ({ value: fallback })));
    check('the same payload again applies nothing', calls.length === 0, calls);
    toggles.resolve({ ...payload((fallback) => ({ value: fallback })), keyboard_keys_only: { value: false, locked: true } });
    check('a locked value wins over a stored pick', JSON.stringify(calls) === '["setKeysOnly(false)"]', calls);
}

{
    const platform = Object.getOwnPropertyDescriptor(navigator, 'platform');
    Object.defineProperty(navigator, 'platform', { value: 'MacIntel', configurable: true });
    const { toggles, calls } = rig();
    toggles.resolve(payload((fallback) => ({ value: fallback })));
    if (platform) Object.defineProperty(navigator, 'platform', platform);
    else Reflect.deleteProperty(navigator, 'platform');
    check('raw pointer motion turns off by default on a macOS desktop, and nothing else moves',
          JSON.stringify(calls) === '["setRawPointerMotion(false)"]', calls);
}

{
    const { toggles, calls, attach } = rig(false);
    toggles.resolve(payload((fallback) => ({ value: fallback })));
    toggles.pick('setKeyboardKeysOnly', true);
    toggles.push({ mac_ctrl_click_as_right_click: true });
    attach();
    toggles.applyAll();
    check('without a handler the values are kept, and a handler made later is given them',
          JSON.stringify(calls) === JSON.stringify(['setRawPointerMotion(true)', 'setMacCmdAsCtrl(true)',
                                                    'setMacCtrlClickAsRightClick(true)', 'setKeysOnly(true)',
                                                    'setPreeditOnPage(false)', 'setMacOptionAsAlt(false)']), calls);
}

{
    const { toggles, calls, stored } = rig();
    const warned: unknown[] = [];
    const warn = console.warn;
    console.warn = (...args: unknown[]): void => { warned.push(args); };
    const handled = toggles.pick('setImePreedit', true);
    toggles.pick('setImePreedit', 'box');
    console.warn = warn;
    check('ime_preedit: a pick that is none of its names is warned of, and neither stored nor applied',
          handled && warned.length === 2 && stored.size === 0 && calls.length === 0, { warned, calls });
    toggles.push({ ime_preedit: 'page' });
    toggles.push({ ime_preedit: 'remote' });
    check('ime_preedit: a settings message applies the name it carries',
          JSON.stringify(calls) === '["setPreeditOnPage(true)","setPreeditOnPage(false)"]', calls);
}

{
    const { toggles, calls, stored } = rig();
    const base = payload((fallback) => ({ value: fallback }));
    toggles.resolve({ ...base, ime_preedit: { value: 'page', overridden: true, allowed: ['remote', 'page'] } });
    check('ime_preedit: an operator\'s page shows the preedit on the page', JSON.stringify(calls) === '["setPreeditOnPage(true)"]', calls);
    calls.length = 0;
    stored.set('ime_preedit', 'remote');
    toggles.resolve({ ...base, ime_preedit: { value: 'page', overridden: true, allowed: ['remote', 'page'] } });
    check('ime_preedit: a stored remote wins over a server value that is not locked', JSON.stringify(calls) === '["setPreeditOnPage(false)"]', calls);
    calls.length = 0;
    toggles.resolve({ ...base, ime_preedit: { value: 'page', locked: true, allowed: ['remote', 'page'] } });
    check('ime_preedit: a locked page wins over a stored pick', JSON.stringify(calls) === '["setPreeditOnPage(true)"]', calls);
    calls.length = 0;
    stored.set('ime_preedit', 'box');
    toggles.resolve({ ...base, ime_preedit: { value: 'page', overridden: true, allowed: ['remote', 'page'] } });
    check('ime_preedit: a stored value that is none of its names is passed over', calls.length === 0, calls);
}

{
    const { toggles, calls, stored } = rig();
    const base = payload((fallback) => ({ value: fallback }));
    stored.set('ime_preedit', 'page');
    toggles.resolve({ ...base, ime_preedit: { value: 'remote', allowed: ['remote', 'page'] } });
    calls.length = 0;
    toggles.resolve({ ...base, ime_preedit: { value: 'remote', overridden: true, allowed: ['remote'] } });
    check('ime_preedit: a stored page gives way once the operator allows remote alone',
          JSON.stringify(calls) === '["setPreeditOnPage(false)"]', calls);
}

process.exit(failed ? 1 : 0);
